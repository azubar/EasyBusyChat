// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.7.0 behaviour: arbitrary chat menu actions, onComplete, dynamic chat actions, access token
// rotation / authMode, new web plugin settings and the plugin 401 detector.
// No network, no remote plugin: the fake records every render, unmount and posted event.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };
const API = 'https://api.easy-busy.cloud/chats/v1/company/chats?token=secret';

async function setup({ settings, pluginApi = true, storedToken = null, actions } = {}) {
  let now = 1000000, nextTimer = 0, hash = '#provider=Telegram&accountid=account-1&chatid=77';
  const timers = new Map(), nodes = {}, events = [], renders = [], storageWrites = [], fetches = [];
  let unmounts = 0;
  const storage = new Map(storedToken === null ? [] : [['token', storedToken]]);
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 1 };
  if (settings) config.webPluginSettings = settings;
  if (actions) config.chatMenuActions = actions;
  const location = { href: 'https://tauri.localhost/' + hash };
  Object.defineProperty(location, 'hash', { get: () => hash, set(v) { hash = v.startsWith('#') ? v : '#' + v; } });
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  function Notification() {}
  Notification.permission = 'denied';
  const fetchResponses = [];
  const window = {
    location, addEventListener() {},
    localStorage: {
      getItem: k => (storage.has(k) ? storage.get(k) : null),
      setItem(k, v) { storageWrites.push([k, v]); storage.set(k, String(v)); },
      removeItem(k) { storage.delete(k); },
    },
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return config;
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() { unmounts++; },
    fetch(input) { fetches.push(input); const p = Promise.resolve({ status: fetchResponses.shift() ?? 200 }); return p; },
  };
  if (pluginApi) window.chatsPluginApi = { apiVersion: 1, views: ['workspace', 'conversation'] };
  window.renderChatsApp = (id, props) => renders.push(props);
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    getElementById(id) { return nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; queueMicrotask(() => node.onload?.()); } },
    addEventListener() {},
  };
  const FakeDate = { now: () => now };
  const context = vm.createContext({ window, document, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, Notification,
    Date: FakeDate,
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
  const h = {
    window, document, renders, events, storage, storageWrites, fetches, fetchResponses, flush, advance,
    unmounts: () => unmounts,
    last: () => renders[renders.length - 1],
    dispatch: msg => window.easybusychat.__dispatchMessage(msg),
    eventsNamed: name => events.filter(e => e.event === name),
    // Opens the chat in the plugin and returns the action list (resolves dynamic requests itself if asked).
    open: payload => h.last().callbacks.onOpenChat(payload || { chat: { id: '77' }, contact: null, provider: 'Telegram', accountId: 'account-1' }),
  };
  return h;
}
const plain = value => JSON.parse(JSON.stringify(value));
const ids = actions => plain(actions.map(a => a.id));
const selection = props => [props.selectedProvider, props.selectedAccountId, props.selectedChatId];
const STANDARD_IDS = ['view_contact', 'create_contact', 'link_contact', 'create_opportunity'];

const cases = [
  ['default list keeps the 4 standard actions with Ukrainian labels', async () => {
    const h = await setup();
    const actions = await h.open();
    assert.deepEqual(ids(actions), STANDARD_IDS);
    assert.equal(actions[0].label, 'Відкрити контакт');
    assert.equal(actions[3].description, 'Створити угоду в BAS на основі даних чату');
    for (const a of actions) assert.equal(typeof a.callback, 'function');
  }],
  ['an arbitrary id passes through with variant, htmlIcon, htmlClass, htmlId and serverState', async () => {
    const h = await setup();
    const icon = '<svg viewBox="0 0 24 24">\n\t<path d="M0 0h24v24H0z"/>\r\n</svg>';
    const result = h.window.setChatMenuActions([
      { id: 'crm.create:lead-1', label: 'Створити лід', description: 'Лід у CRM', variant: 'secondary',
        htmlIcon: icon, htmlClass: 'eb-btn primary_x', htmlId: 'lead-btn:1', serverState: { kind: 'lead', ids: [1, 2], nested: { a: null } } },
      { id: 'icon_only', label: '', htmlIcon: '<b>i</b>', description: 'Тільки іконка' },
      'view_contact',
      { id: 'create_contact', label: 'Мій підпис' },
    ]);
    assert.notEqual(result, false);
    const actions = await h.open();
    assert.deepEqual(ids(actions), ['crm.create:lead-1', 'icon_only', 'view_contact', 'create_contact']);
    const { callback, ...first } = actions[0];
    assert.deepEqual(plain(first), { id: 'crm.create:lead-1', label: 'Створити лід', description: 'Лід у CRM', variant: 'secondary',
      htmlIcon: icon, htmlClass: 'eb-btn primary_x', htmlId: 'lead-btn:1', serverState: { kind: 'lead', ids: [1, 2], nested: { a: null } } });
    assert.equal(actions[1].label, '');
    assert.equal(actions[2].label, 'Відкрити контакт');
    assert.equal(actions[2].description, 'Відкрити картку контакту в BAS');
    assert.equal(actions[3].label, 'Мій підпис');
    assert.equal(actions[3].description, 'Створити новий контакт в BAS на основі даних чату');
    assert.equal('serverState' in actions[2], false);
  }],
  ['invalid lists are rejected as a whole and the previous list stays', async () => {
    const h = await setup();
    assert.notEqual(h.window.setChatMenuActions([{ id: 'custom', label: 'Custom' }]), false);
    const tooMany = Array.from({ length: 21 }, (_, i) => ({ id: 'a' + i, label: 'A' + i }));
    const bad = [
      null, {}, 'view_contact',
      [{ id: 'bad id', label: 'x' }],
      [{ id: '', label: 'x' }],
      [{ id: 'x'.repeat(65), label: 'x' }],
      [{ id: 'dup', label: 'a' }, { id: 'dup', label: 'b' }],
      ['view_contact', { id: 'view_contact' }],
      tooMany,
      [{ id: 'v', label: 'x', variant: 'primary' }],
      [{ id: 'v', label: 'x', icon: 'old' }],
      [{ id: 'nolabel' }],
      [{ id: 'emptylabel', label: '' }],
      ['custom_string'],
      [{ id: 'c', label: 'a\u0001b' }],
      [{ id: 'c', label: 'x'.repeat(201) }],
      [{ id: 'c', label: 'x', description: 'd'.repeat(501) }],
      [{ id: 'c', label: 'x', htmlClass: 'a;b' }],
      [{ id: 'c', label: 'x', htmlId: '1abc' }],
      [{ id: 'c', label: 'x', htmlIcon: 'a\u0000' }],
      [{ id: 'c', label: 'x', serverState: 'x'.repeat(16384) }],
      [{ id: 'c', label: 5 }],
      [null],
    ];
    for (const list of bad) assert.equal(h.window.setChatMenuActions(list), false, JSON.stringify(list)?.slice(0, 60));
    assert.notEqual(h.window.setChatMenuActions(Array.from({ length: 20 }, (_, i) => ({ id: 'a' + i, label: 'A' + i }))), false, '20 items are allowed');
    assert.notEqual(h.window.setChatMenuActions([{ id: 'c', label: 'x', serverState: 'x'.repeat(16000) }]), false);
    assert.equal(h.window.setChatMenuActions([{ id: 'zz', label: 'x', variant: 'nope' }]), false);
    const actions = await h.open();
    assert.deepEqual(ids(actions), ['c']);
    assert.notEqual(h.window.setChatMenuActions([]), false, 'an empty list is valid');
    assert.deepEqual(plain(await h.open()), []);
  }],
  ['chat_action carries actionId and serverState; success with contact → onComplete({contact})', async () => {
    const h = await setup();
    h.window.setChatMenuActions([{ id: 'crm_lead', label: 'Лід', serverState: { step: 2 } }, 'view_contact']);
    const actions = await h.open();
    const calls = [];
    const pending = actions[0].callback({ serverState: { step: 2 }, onComplete: (...args) => { calls.push(args); } });
    await h.flush();
    const sent = h.eventsNamed('chat_action');
    assert.equal(sent.length, 1);
    assert.equal(sent[0].payload.actionId, 'crm_lead');
    assert.deepEqual(sent[0].payload.serverState, { step: 2 });
    assert.equal(sent[0].payload.provider, 'Telegram');
    assert.equal(typeof sent[0].reqId, 'number');
    h.dispatch({ event: 'action_result', reqId: sent[0].reqId, success: true, payload: { contact: { id: 'c-1', fullName: 'X' }, other: 1 } });
    const result = await pending;
    assert.deepEqual(plain(result), { contact: { id: 'c-1', fullName: 'X' }, other: 1 });
    assert.equal(calls.length, 1);
    assert.deepEqual(plain(calls[0]), [{ contact: { id: 'c-1', fullName: 'X' } }]);
    // A standard action without serverState sends none.
    actions[1].callback({ onComplete() {} });
    await h.flush();
    const second = h.eventsNamed('chat_action')[1];
    assert.equal(second.payload.actionId, 'view_contact');
    assert.equal('serverState' in second.payload, false);
  }],
  ['success without contact calls onComplete() with no arguments', async () => {
    const h = await setup();
    const actions = await h.open();
    const calls = [];
    const pending = actions[0].callback({ onComplete: (...args) => calls.push(args) });
    await h.flush();
    const sent = h.eventsNamed('chat_action')[0];
    h.dispatch({ event: 'action_result', reqId: sent.reqId, success: true, payload: { contact: null } });
    await pending;
    assert.deepEqual(calls, [[]]);
  }],
  ['rejection still calls onComplete() and propagates the error', async () => {
    const h = await setup();
    const actions = await h.open();
    const calls = [];
    const pending = actions[1].callback({ onComplete: (...args) => calls.push(args) });
    await h.flush();
    const sent = h.eventsNamed('chat_action')[0];
    h.dispatch({ event: 'action_result', reqId: sent.reqId, success: false, error: 'Скасовано' });
    await assert.rejects(pending, /Скасовано/);
    assert.deepEqual(calls, [[]]);
  }],
  ['timeout (30 s) still calls onComplete()', async () => {
    const h = await setup();
    const actions = await h.open();
    const calls = [];
    const pending = actions[0].callback({ onComplete: (...args) => calls.push(args) });
    let rejected = null;
    pending.catch(e => { rejected = e; });
    await h.advance(29999);
    assert.equal(calls.length, 0);
    await h.advance(2);
    assert.match(rejected.message, /30 секунд/);
    assert.deepEqual(calls, [[]]);
    // A throwing onComplete never breaks the callback result.
    const again = actions[0].callback({ onComplete() { throw new Error('boom'); } });
    await h.flush();
    h.dispatch({ event: 'action_result', reqId: h.eventsNamed('chat_action')[1].reqId, success: true, payload: {} });
    await again;
  }],
  ['dynamic actions: request event shape and the reply is used', async () => {
    const h = await setup({ settings: { ...DEFAULTS, dynamicChatActions: true, dynamicChatActionsTimeoutMs: 1000 } });
    const opening = h.open({ chat: { id: '77', title: 'T' }, contact: { id: 'k' }, provider: 'Telegram', accountId: 'account-1' });
    await h.flush();
    const requests = h.eventsNamed('chat_actions_request');
    assert.equal(requests.length, 1);
    const request = requests[0];
    assert.equal(typeof request.reqId, 'number');
    assert.deepEqual(plain(request.payload), { reqId: request.reqId, chat: { id: '77', title: 'T' }, contact: { id: 'k' },
      provider: 'Telegram', accountId: 'account-1', chatId: '77', generation: 1 });
    h.dispatch({ event: 'chat_actions', reqId: request.reqId, actions: [{ id: 'dyn_1', label: 'Динамічна', serverState: [1] }, 'link_contact'] });
    const actions = await opening;
    assert.deepEqual(ids(actions), ['dyn_1', 'link_contact']);
    assert.equal(actions[1].label, 'Прив\'язати контакт');
    actions[0].callback({});
    await h.flush();
    const sent = h.eventsNamed('chat_action')[0];
    assert.deepEqual(sent.payload.serverState, [1]);
    assert.ok(sent.reqId > request.reqId, 'one reqId counter for chat_action and chat_actions_request');
  }],
  ['dynamic actions: timeout falls back to the static list, a late reply is ignored', async () => {
    const h = await setup({ settings: { ...DEFAULTS, dynamicChatActions: true, dynamicChatActionsTimeoutMs: 500 } });
    h.window.setChatMenuActions([{ id: 'static_1', label: 'Статична' }]);
    let actions = null;
    h.open().then(a => { actions = a; });
    await h.advance(499);
    assert.equal(actions, null);
    await h.advance(1);
    assert.deepEqual(ids(actions), ['static_1']);
    const request = h.eventsNamed('chat_actions_request')[0];
    h.dispatch({ event: 'chat_actions', reqId: request.reqId, actions: [{ id: 'late', label: 'Пізно' }] });
    await h.flush();
    assert.deepEqual(ids(actions), ['static_1']);
  }],
  ['dynamic actions: invalid reply or success:false → static list; cancel → static list', async () => {
    const h = await setup({ settings: { ...DEFAULTS, dynamicChatActions: true } });
    let opening = h.open();
    await h.flush();
    let request = h.eventsNamed('chat_actions_request').pop();
    h.dispatch({ event: 'chat_actions', reqId: request.reqId, actions: [{ id: 'ok', label: 'ok' }, { id: 'bad id', label: 'x' }] });
    assert.deepEqual(ids((await opening)), STANDARD_IDS);
    opening = h.open();
    await h.flush();
    request = h.eventsNamed('chat_actions_request').pop();
    h.dispatch({ event: 'chat_actions', reqId: request.reqId, success: false, actions: [{ id: 'ok', label: 'ok' }] });
    assert.deepEqual(ids((await opening)), STANDARD_IDS);
    opening = h.open();
    await h.flush();
    h.window.navigateChat('#provider=Viber&accountid=a-2&chatid=1');
    assert.deepEqual(ids((await opening)), STANDARD_IDS);
    // Disabled again: no request at all.
    h.window.setWebPluginSettings({ ...DEFAULTS, dynamicChatActions: false });
    const before = h.eventsNamed('chat_actions_request').length;
    assert.deepEqual(ids((await h.open())), STANDARD_IDS);
    assert.equal(h.eventsNamed('chat_actions_request').length, before);
  }],
  ['dynamic settings change needs no re-render', async () => {
    const h = await setup();
    const count = h.renders.length;
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, dynamicChatActions: true, dynamicChatActionsTimeoutMs: 2000 });
    assert.equal(result.changed, true);
    assert.equal(h.renders.length, count);
    for (const bad of [{ dynamicChatActions: 'yes' }, { dynamicChatActionsTimeoutMs: 499 }, { dynamicChatActionsTimeoutMs: 10001 },
      { dynamicChatActionsTimeoutMs: 1000.5 }, { dynamicChatActionsTimeoutMs: null }]) {
      assert.throws(() => h.window.setWebPluginSettings({ ...DEFAULTS, ...bad }), JSON.stringify(bad));
    }
  }],
  ['setChatMenuActions after render does not unmount and keeps the selection', async () => {
    const h = await setup();
    const first = h.last();
    const result = h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    await h.advance(500);
    assert.deepEqual({ ...result }, { rendered: true, changed: true, remounted: false, refreshed: false });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.renders.length, 2);
    assert.notEqual(h.last().callbacks, first.callbacks);
    assert.deepEqual(selection(h.last()), ['Telegram', 'account-1', '77']);
    assert.deepEqual(ids((await h.open())), ['x']);
    const same = h.window.setChatMenuActions([{ id: 'x', label: 'X' }]);
    assert.equal(same.changed, false);
    assert.equal(h.renders.length, 2);
  }],
  ['setAccessToken re-renders with the new token without unmount (memory mode)', async () => {
    const h = await setup({ storedToken: 'stale-token' });
    assert.equal(h.renders[0].authMode, 'memory');
    assert.equal(h.storage.has('token'), false, 'a stale localStorage.token is removed');
    const result = h.window.setAccessToken('rotated-token');
    assert.deepEqual({ ...result }, { rendered: true, changed: true, remounted: false });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.last().accessToken, 'rotated-token');
    assert.equal(h.last().authMode, 'memory');
    assert.deepEqual(selection(h.last()), selection(h.renders[0]));
    assert.equal(h.storageWrites.length, 0, 'memory mode never writes localStorage.token');
    assert.equal(h.window.setAccessToken('rotated-token').changed, false);
    for (const bad of ['', '   ', null, 5]) assert.throws(() => h.window.setAccessToken(bad));
  }],
  ['legacy-storage mode writes localStorage.token like 0.6.6', async () => {
    const h = await setup({ settings: { ...DEFAULTS, authMode: 'legacy-storage' } });
    assert.equal(h.renders[0].authMode, 'legacy-storage');
    assert.deepEqual(h.storageWrites, [['token', 'synthetic-token']]);
    h.window.setAccessToken('rotated-token');
    assert.equal(h.storage.get('token'), 'rotated-token');
    assert.equal(h.last().accessToken, 'rotated-token');
    assert.equal(h.unmounts(), 0);
  }],
  ['authMode change after render applies on the next mount only', async () => {
    const h = await setup();
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, authMode: 'legacy-storage' });
    assert.equal(result.authModeAppliesOnNextMount, true);
    assert.equal(h.renders.length, 1, 'a live root never gets a different authMode');
    assert.equal(h.storageWrites.length, 0);
    h.window.navigateChat('#provider=Viber&accountid=a-2&chatid=5');
    await h.advance(200);
    assert.equal(h.unmounts(), 1);
    assert.equal(h.last().authMode, 'legacy-storage');
    assert.deepEqual(h.storageWrites, [['token', 'synthetic-token']]);
    const back = h.window.setWebPluginSettings({ ...DEFAULTS, authMode: 'legacy-storage', muted: true });
    assert.equal('authModeAppliesOnNextMount' in back, false);
    assert.equal(h.last().authMode, 'legacy-storage');
  }],
  ['an older plugin without chatsPluginApi gets 0.6.6 props (no authMode, no view, legacy token)', async () => {
    const h = await setup({ pluginApi: false, settings: { ...DEFAULTS, view: 'conversation', productType: 'Crm' } });
    assert.equal('authMode' in h.renders[0], false);
    assert.equal('view' in h.renders[0], false);
    assert.equal(h.renders[0].productType, 'Crm');
    assert.deepEqual(h.storageWrites, [['token', 'synthetic-token']]);
    const result = h.window.setWebPluginSettings({ ...DEFAULTS });
    assert.equal(result.pluginApiVersion, null);
  }],
  ['new settings fields are passed only when present', async () => {
    const h = await setup();
    for (const key of ['view', 'chatActionsLayout', 'chatActionsLabel', 'noProvidersMessageText', 'productType', 'changeTitleOnNewMessage',
      'dynamicChatActions', 'dynamicChatActionsTimeoutMs']) {
      assert.equal(key in h.renders[0], false, key);
    }
    const full = { ...DEFAULTS, view: 'conversation', chatActionsLayout: 'dropdown', chatActionsLabel: 'Дії',
      noProvidersMessageText: 'Підключіть канал', productType: 'Chat', changeTitleOnNewMessage: false };
    const result = h.window.setWebPluginSettings(full);
    assert.equal(result.rendered, true);
    assert.equal(result.pluginApiVersion, 1);
    assert.equal(h.unmounts(), 0);
    const props = h.last();
    for (const key of Object.keys(full).filter(k => !(k in DEFAULTS))) assert.equal(props[key], full[key], key);
    assert.equal('dynamicChatActions' in props, false);
    h.window.setWebPluginSettings({ ...DEFAULTS, chatActionsLayout: 'inline' });
    assert.equal(h.last().chatActionsLayout, 'inline');
    assert.equal('view' in h.last(), false, 'absent field → plugin default');
    // MuteNotifications keeps the other fields.
    h.window.setMutedState(true);
    assert.equal(h.last().chatActionsLayout, 'inline');
    assert.equal(h.last().disableBrowserNotifications, true);
    const count = h.renders.length;
    for (const bad of [{ view: 'full' }, { view: null }, { chatActionsLayout: 'grid' }, { chatActionsLabel: '' }, { chatActionsLabel: 'x'.repeat(101) },
      { chatActionsLabel: 'a\nb' }, { noProvidersMessageText: 'x'.repeat(501) }, { productType: 'crm' }, { changeTitleOnNewMessage: 'no' },
      { authMode: 'cookie' }, { authMode: null }]) {
      assert.throws(() => h.window.setWebPluginSettings({ ...DEFAULTS, ...bad }), JSON.stringify(bad));
    }
    assert.equal(h.renders.length, count);
  }],
  ['kk-KZ is passed to the plugin as ru-RU and reported as effectiveLang', async () => {
    const h = await setup({ settings: { ...DEFAULTS, lang: 'kk-KZ' } });
    assert.equal(h.renders[0].lang, 'ru-RU');
    assert.equal(h.document.documentElement.lang, 'kk-KZ');
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'kk-KZ', muted: true });
    assert.equal(result.lang, 'kk-KZ');
    assert.equal(result.effectiveLang, 'ru-RU');
    const other = h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'es-ES' });
    assert.equal(other.effectiveLang, 'es-ES');
    assert.equal(h.last().lang, 'es-ES');
  }],
  ['a 401 from api.easy-busy.cloud posts one auth_error per 30 s; other hosts and statuses do not', async () => {
    const h = await setup();
    const f = h.window.fetch;
    h.fetchResponses.push(200);
    await f(API);
    await h.flush();
    assert.equal(h.eventsNamed('auth_error').length, 0, '200 is not an auth error');
    h.fetchResponses.push(401);
    await f('https://example.com/x');
    h.fetchResponses.push(403);
    await f(API);
    await h.flush();
    assert.equal(h.eventsNamed('auth_error').length, 0, 'other hosts / statuses are ignored');
    h.fetchResponses.push(401, 401);
    const response = await f({ url: API });
    assert.equal(response.status, 401, 'the caller still gets the original response');
    await f(API);
    await h.flush();
    const errors = h.eventsNamed('auth_error');
    assert.equal(errors.length, 1, 'throttled');
    assert.deepEqual(plain(errors[0].payload), { source: 'plugin', code: 'api_unauthorized', status: 401, generation: 1 });
    assert.equal(JSON.stringify(errors[0]).includes('secret'), false, 'no URL query or token in the payload');
    await h.advance(30000);
    h.fetchResponses.push(401);
    await f(API);
    await h.flush();
    assert.equal(h.eventsNamed('auth_error').length, 2, 'again after 30 s');
    assert.equal(f.__easybusyAuthWatch, true);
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
