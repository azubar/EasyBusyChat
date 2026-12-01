// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.7.1 page behaviour: plugin_load_error, chat_closed, unread_changed, forced refresh of the
// open chat after SetChatMenuActions, re-selection after conversation → workspace, no
// selectedPhone, one popup per notification and easybusyHostApi.applyDraft.
// No network, no remote plugin, no message is ever sent.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };
const CHAT_A = { chat: { id: '77' }, contact: null, provider: 'telegram', accountId: 'account-1' };
const CHAT_B = { chat: { id: '88' }, contact: null, provider: 'telegram', accountId: 'account-1' };

// plugin: 'ready' (renderChatsApp + resolved chatsPluginReady), 'legacy' (no chatsPluginReady, no api),
// 'reject' (chatsPluginReady rejects), 'event' (only the chatsPluginLoadError event), 'never', 'throw'.
async function setup({ settings, plugin = 'ready', hash: startHash, rejectMessage } = {}) {
  let now = 1000000, nextTimer = 0, hash = startHash || '#provider=Telegram&accountid=account-1&chatid=77';
  const timers = new Map(), nodes = {}, events = [], renders = [], notifications = [], keydowns = [], inputs = [], shown = [];
  let unmounts = 0;
  const listeners = {};
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 3 };
  if (settings) config.webPluginSettings = settings;
  const location = { href: 'https://tauri.localhost/' + hash };
  Object.defineProperty(location, 'hash', { get: () => hash, set(v) { hash = v.startsWith('#') ? v : '#' + v; } });
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  function Notification(title) { notifications.push(title); }
  Notification.permission = 'granted';
  class Event { constructor(type, init) { this.type = type; Object.assign(this, init || {}); } }
  class KeyboardEvent extends Event {}
  class CustomEvent extends Event {}
  class HTMLTextAreaElement {}
  const valueStore = new WeakMap();
  Object.defineProperty(HTMLTextAreaElement.prototype, 'value', {
    get() { return valueStore.get(this) ?? ''; },
    set(v) { valueStore.set(this, String(v)); },
    configurable: true,
  });
  const textarea = new HTMLTextAreaElement();
  textarea.dispatchEvent = event => { inputs.push({ type: event.type, bubbles: event.bubbles, value: textarea.value }); return true; };
  let inputMounted = false;
  const container = { querySelector: sel => (inputMounted && sel === 'textarea[data-testid="message-input"]' ? textarea : null) };
  const window = {
    location,
    addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { listeners[type] = (listeners[type] || []).filter(f => f !== fn); },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return config;
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() { unmounts++; },
    HTMLTextAreaElement,
  };
  const installRender = () => {
    window.renderChatsApp = (id, props) => {
      if (plugin === 'throw') throw new Error('Invalid Chats view at https://chats.easy-busy.cloud/x.js?token=abc');
      renders.push(props);
    };
  };
  let rejectReady = null;
  if (plugin === 'ready') {
    installRender();
    window.chatsPluginApi = { apiVersion: 1, views: ['workspace', 'conversation'] };
    window.chatsPluginReady = Promise.resolve(window.chatsPluginApi);
  } else if (plugin === 'legacy' || plugin === 'throw') {
    installRender();
  } else if (plugin === 'reject') {
    window.chatsPluginReady = new Promise((_, reject) => { rejectReady = reject; });
    window.chatsPluginReady.catch(() => {});
  }
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector(sel) { return sel === '[data-chat-message]' ? messageEl : null; },
    getElementById(id) { return id === 'chat_container' ? container : nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; queueMicrotask(() => node.onload?.()); } },
    addEventListener() {},
    dispatchEvent(event) { keydowns.push(event.key); return true; },
  };
  const messageEl = { textContent: '', style: {} };
  const context = vm.createContext({ window, document, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, String, Number,
    Notification, Event, KeyboardEvent, CustomEvent, Date: { now: () => now },
    console: { log() {}, warn() {}, error() {} },
    setInterval: (fn, d) => schedule(fn, d, true), clearInterval: id => timers.delete(id),
    setTimeout: (fn, d) => schedule(fn, d, false), clearTimeout: id => timers.delete(id),
  });
  window.showHtmlNotificationProbe = shown;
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
    window, document, renders, events, notifications, keydowns, inputs, textarea, messageEl, flush, advance,
    unmounts: () => unmounts,
    mountInput: v => { inputMounted = v; },
    rejectReady: msg => rejectReady(new Error(msg)),
    fireLoadError: detail => (listeners.chatsPluginLoadError || []).forEach(fn => fn(new CustomEvent('chatsPluginLoadError', { detail }))),
    last: () => renders[renders.length - 1],
    named: name => events.filter(e => e.event === name),
    open: payload => h.last().callbacks.onOpenChat(payload || CHAT_A),
    close: payload => h.last().callbacks.onCloseChat(payload || CHAT_A),
  };
  return h;
}
const plain = value => JSON.parse(JSON.stringify(value));
const selection = props => [props.selectedProvider, props.selectedAccountId, props.selectedChatId];
const closedOf = e => ({ provider: e.provider, accountId: e.accountId, chatId: e.chatId });

const cases = [
  // ── 1. plugin_load_error ──
  ['loader rejection posts plugin_load_error stage=loader once, sanitized, user message kept', async () => {
    const h = await setup({ plugin: 'reject' });
    h.rejectReady('Unable to load https://chats.easy-busy.cloud/plugin/0.css?v=12&token=synthetic-token token=synthetic-token ' + 'x'.repeat(600));
    await h.flush();
    h.fireLoadError('Unable to load Chats plugin asset');
    await h.advance(31000);
    const errors = h.named('plugin_load_error');
    assert.equal(errors.length, 1, 'once per initialization');
    assert.equal(errors[0].stage, 'loader');
    assert.equal(errors[0].generation, 3);
    assert.equal(typeof errors[0].message, 'string');
    assert.ok(errors[0].message.length <= 500);
    assert.ok(errors[0].message.startsWith('Unable to load https://chats.easy-busy.cloud/plugin/0.css'));
    assert.equal(errors[0].message.includes('?'), false, 'no query string');
    assert.equal(JSON.stringify(errors[0]).includes('synthetic-token'), false, 'no token');
    assert.equal(h.messageEl.textContent, 'Помилка завантаження плагіну чату');
    assert.equal(h.renders.length, 0);
    assert.equal(h.named('error').length, 1);
  }],
  ['the chatsPluginLoadError event alone (no chatsPluginReady) is reported as loader', async () => {
    const h = await setup({ plugin: 'event' });
    h.fireLoadError('Chats plugin loading timed out');
    await h.flush();
    const errors = h.named('plugin_load_error');
    assert.deepEqual(plain(errors.map(e => [e.stage, e.message])), [['loader', 'Chats plugin loading timed out']]);
  }],
  ['no plugin within 30 s → stage=timeout with the existing message', async () => {
    const h = await setup({ plugin: 'never' });
    await h.advance(29800);
    assert.equal(h.named('plugin_load_error').length, 0);
    await h.advance(300);
    const errors = h.named('plugin_load_error');
    assert.equal(errors.length, 1);
    assert.equal(errors[0].stage, 'timeout');
    assert.equal(h.messageEl.textContent, 'Чат не завантажився протягом 30 секунд');
  }],
  ['renderChatsApp throwing → stage=render without URL query', async () => {
    const h = await setup({ plugin: 'throw' });
    const errors = h.named('plugin_load_error');
    assert.equal(errors.length, 1);
    assert.equal(errors[0].stage, 'render');
    assert.equal(errors[0].message, 'Invalid Chats view at https://chats.easy-busy.cloud/x.js');
  }],
  ['a successful load posts no plugin_load_error', async () => {
    const h = await setup();
    assert.equal(h.named('plugin_load_error').length, 0);
    assert.equal(h.renders.length, 1);
  }],
  // ── 2. chat_closed ──
  ['chat_closed after onCloseChat, and for the previous chat when the workspace switches chats', async () => {
    const h = await setup();
    await h.open(CHAT_A);
    await h.open(CHAT_A); // re-query after an action: no close
    assert.equal(h.named('chat_closed').length, 0);
    await h.open(CHAT_B);
    await h.close({ ...CHAT_A }); // stale close of A from the plugin: already reported
    h.close(CHAT_B);
    const closed = h.named('chat_closed');
    assert.deepEqual(plain(closed.map(closedOf)), [
      { provider: 'telegram', accountId: 'account-1', chatId: '77' },
      { provider: 'telegram', accountId: 'account-1', chatId: '88' },
    ]);
    assert.equal(closed[0].generation, 3);
    assert.deepEqual(Object.keys(closed[0]).sort(), ['accountId', 'chatId', 'event', 'generation', 'provider']);
    h.close(CHAT_B);
    assert.equal(h.named('chat_closed').length, 2, 'a repeated close is ignored');
  }],
  ['numeric ids become strings; a remount (navigateChat) closes the open chat', async () => {
    const h = await setup();
    await h.open({ chat: { id: 77 }, provider: 'telegram', accountId: 5 });
    h.window.navigateChat('#provider=Viber&accountid=a-2&chatid=1');
    await h.advance(200);
    assert.equal(h.unmounts(), 1);
    assert.deepEqual(plain(h.named('chat_closed').map(closedOf)), [{ provider: 'telegram', accountId: '5', chatId: '77' }]);
  }],
  // ── 3. unread_changed ──
  ['unread_changed is off by default and never a plugin prop', async () => {
    const h = await setup();
    await h.open(CHAT_A);
    await h.last().callbacks.onNotification({ chat: { id: '77' }, source: 'telegram', accountId: 'account-1', body: { text: 'hi' } });
    await h.advance(70000);
    assert.equal(h.named('unread_changed').length, 0);
    h.window.setWebPluginSettings({ ...DEFAULTS, unreadChangedDebounceMs: 1000 });
    assert.equal('unreadChangedDebounceMs' in h.last(), false);
    for (const bad of [1, 499, 60001, -1, 1000.5, '1000', null, true]) {
      assert.throws(() => h.window.setWebPluginSettings({ ...DEFAULTS, unreadChangedDebounceMs: bad }), String(bad));
    }
  }],
  ['unread_changed is debounced, the last trigger wins, 0 disables it again', async () => {
    const h = await setup({ settings: { ...DEFAULTS, unreadChangedDebounceMs: 500 } });
    const before = h.renders.length;
    await h.last().callbacks.onNotification({ chat: { id: '88' }, source: 'telegram', accountId: 'account-1', body: { text: 'x' } });
    await h.advance(300);
    await h.open(CHAT_A);
    await h.advance(499);
    assert.equal(h.named('unread_changed').length, 0);
    await h.advance(1);
    let hints = h.named('unread_changed');
    assert.equal(hints.length, 1);
    assert.deepEqual(plain(hints[0]), { event: 'unread_changed', reason: 'chat_opened', provider: 'telegram', accountId: 'account-1', chatId: '77', generation: 3 });
    await h.last().callbacks.onNotification({ chat: { id: 88 }, source: 'telegram', accountId: 'account-1' });
    await h.advance(500);
    hints = h.named('unread_changed');
    assert.deepEqual(plain([hints[1].reason, hints[1].chatId]), ['notification', '88']);
    h.close(CHAT_A);
    await h.advance(500);
    assert.equal(h.named('unread_changed')[2].reason, 'chat_closed');
    h.window.setWebPluginSettings({ ...DEFAULTS, unreadChangedDebounceMs: 0 });
    await h.last().callbacks.onNotification({ chat: { id: '88' } });
    await h.advance(60000);
    assert.equal(h.named('unread_changed').length, 3);
    assert.equal(h.renders.length, before, 'the setting alone never re-renders');
  }],
  // ── 4. forced refresh after SetChatMenuActions ──
  ['workspace: SetChatMenuActions refreshes the open chat (Escape + respelled selection), no unmount', async () => {
    const h = await setup();
    await h.open(CHAT_B); // the user opened 88, the hash still says 77
    const count = h.renders.length;
    const result = h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    assert.deepEqual({ ...result }, { rendered: true, changed: true, remounted: false, refreshed: true });
    assert.equal(h.unmounts(), 0);
    assert.deepEqual(plain(h.keydowns), ['Escape']);
    assert.equal(h.renders.length, count + 1);
    const props = h.last();
    assert.equal(props.selectedProvider.toLowerCase(), 'telegram');
    assert.notEqual(props.selectedProvider, h.renders[count - 1].selectedProvider);
    assert.deepEqual(selection(props).slice(1), ['account-1', '88']);
    // The plugin closes and reopens the same chat: no chat_closed.
    h.close(CHAT_B);
    const actions = await h.open(CHAT_B);
    assert.deepEqual(plain(actions.map(a => a.id)), ['x']);
    await h.advance(20000);
    assert.equal(h.named('chat_closed').length, 0);
    // A second refresh uses yet another spelling.
    const spelled = props.selectedProvider;
    h.window.setChatMenuActions([{ id: 'y', label: 'Y' }]);
    assert.notEqual(h.last().selectedProvider, spelled);
    assert.equal(h.last().selectedProvider.toLowerCase(), 'telegram');
  }],
  ['refresh: a chat that is not reopened within 10 s is reported closed', async () => {
    const h = await setup();
    await h.open(CHAT_A);
    h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    h.close(CHAT_A);
    await h.advance(9999);
    assert.equal(h.named('chat_closed').length, 0);
    await h.advance(1);
    assert.deepEqual(plain(h.named('chat_closed').map(closedOf)), [{ provider: 'telegram', accountId: 'account-1', chatId: '77' }]);
  }],
  ['conversation view: refresh re-keys the view without Escape; no chat open → props update only', async () => {
    const h = await setup({ settings: { ...DEFAULTS, view: 'conversation' } });
    let result = h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    assert.equal(result.refreshed, false, 'nothing open yet');
    await h.open(CHAT_A);
    result = h.window.setChatMenuActions([{ id: 'y', label: 'Y' }]);
    assert.equal(result.refreshed, true);
    assert.equal(h.keydowns.length, 0);
    assert.equal(h.last().view, 'conversation');
    assert.deepEqual(selection(h.last()).slice(1), ['account-1', '77']);
  }],
  ['an older plugin (no chatsPluginApi) is not refreshed', async () => {
    const h = await setup({ plugin: 'legacy' });
    await h.open(CHAT_A);
    const result = h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    assert.equal(result.refreshed, false);
    assert.equal(h.keydowns.length, 0);
    assert.deepEqual(selection(h.last()), ['Telegram', 'account-1', '77']);
  }],
  // ── 5. conversation → workspace ──
  ['conversation → workspace re-selects the last opened chat', async () => {
    const h = await setup({ settings: { ...DEFAULTS, view: 'conversation' } });
    await h.open(CHAT_A);
    h.window.setWebPluginSettings({ ...DEFAULTS, view: 'workspace' });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.last().view, 'workspace');
    assert.equal(h.last().selectedProvider.toLowerCase(), 'telegram');
    assert.notEqual(h.last().selectedProvider, 'Telegram');
    assert.deepEqual(selection(h.last()).slice(1), ['account-1', '77']);
    h.close(CHAT_A);
    await h.open(CHAT_A);
    await h.advance(20000);
    assert.equal(h.named('chat_closed').length, 0, 'own re-selection is silent');
    // workspace → workspace keeps the plain in-place update.
    const spelled = h.last().selectedProvider;
    h.window.setWebPluginSettings({ ...DEFAULTS, view: 'workspace', muted: true });
    assert.equal(h.last().selectedProvider, spelled);
  }],
  ['workspace → conversation shows the chat the user opened, not the one 1C selected', async () => {
    const h = await setup();
    await h.open(CHAT_B); // the user opened 88, 1C selected 77
    h.window.setWebPluginSettings({ ...DEFAULTS, view: 'conversation' });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.last().view, 'conversation');
    assert.deepEqual(selection(h.last()).slice(1), ['account-1', '88']);
    h.close(CHAT_B);
    await h.open(CHAT_B);
    h.window.setWebPluginSettings({ ...DEFAULTS, view: 'workspace' });
    assert.deepEqual(selection(h.last()).slice(1), ['account-1', '88']);
    await h.advance(20000);
    assert.equal(h.named('chat_closed').length, 0, 'own re-selection is silent');
  }],
  // ── 6. selectedPhone ──
  ['selectedPhone is no longer a prop (a phone in the hash is harmless)', async () => {
    const h = await setup({ hash: '#provider=Telegram&accountid=account-1&chatid=77&phone=380000000000' });
    assert.equal('selectedPhone' in h.renders[0], false);
    assert.deepEqual(selection(h.renders[0]), ['Telegram', 'account-1', '77']);
  }],
  // ── 7. one popup per message ──
  ['plugin notifications create no page popup; ShowTestNotification still does', async () => {
    const h = await setup();
    await h.last().callbacks.onNotification({ chat: { id: '77', title: 'T' }, from: { fullName: 'F' }, body: { text: 'hi' }, source: 'telegram', accountId: 'account-1', eventType: 'NewMessage' });
    assert.equal(h.notifications.length, 0);
    const sent = h.named('notification');
    assert.equal(sent.length, 1);
    assert.deepEqual(plain([sent[0].title, sent[0].text, sent[0].chatId, sent[0].provider, sent[0].accountId, sent[0].eventType]),
      ['F', 'hi', '77', 'telegram', 'account-1', 'NewMessage']);
    h.window.showHtmlNotification('t', 'b');
    assert.equal(h.notifications.length, 1);
  }],
  // ── 8. applyDraft ──
  ['applyDraft: not_rendered / not_open / shown through the native setter + input event', async () => {
    const early = await setup({ plugin: 'never' });
    assert.equal(early.window.easybusyHostApi.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '77', text: 'x' }), 'not_rendered');
    const h = await setup();
    const api = h.window.easybusyHostApi;
    assert.equal(api.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '77', text: 'x' }), 'not_open', 'no chat open');
    await h.open(CHAT_A);
    assert.equal(api.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '77', text: 'x' }), 'not_open', 'input not mounted');
    h.mountInput(true);
    assert.equal(api.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '88', text: 'x' }), 'not_open', 'another chat');
    assert.equal(api.applyDraft({ provider: 'Telegram', accountId: 'account-1', chatId: 77, text: 'Чернетка\nрядок 2' }), 'shown');
    assert.equal(h.textarea.value, 'Чернетка\nрядок 2');
    assert.deepEqual(plain(h.inputs), [{ type: 'input', bubbles: true, value: 'Чернетка\nрядок 2' }]);
    assert.equal(api.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '77', text: '' }), 'shown');
    assert.equal(h.textarea.value, '');
    for (const bad of [null, 'x', { provider: 'telegram', accountId: 'account-1', chatId: '77' }, { text: 5 }]) {
      assert.throws(() => api.applyDraft(bad));
    }
    assert.equal(h.keydowns.length, 0, 'no key is ever simulated');
    assert.equal(h.named('chat_action').length, 0, 'nothing is sent');
    h.close(CHAT_A);
    assert.equal(api.applyDraft({ provider: 'telegram', accountId: 'account-1', chatId: '77', text: 'x' }), 'not_open', 'closed chat');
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
