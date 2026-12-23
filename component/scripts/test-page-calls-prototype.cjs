// Runs the watcher and startCall of ui/frontend/index.html against fake XHR answers and a fake
// React tree (prototype). No network, no plugin, no microphone, no call is ever made.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const cut = (from, to) => {
  const a = html.indexOf(from), b = html.indexOf(to, a);
  assert.ok(a >= 0 && b > a, from);
  return html.slice(a, b);
};
const source = cut('// ── Call events (prototype)', '// ── Voice calls') +
  cut('// ── Start a call (prototype)', 'function showMessage(text)');

let now = Date.parse('2026-12-23T10:00:00Z');
const events = [], timers = new Map();
let nextTimer = 0, container = null;
class XHR {
  constructor() { this.listeners = []; }
  open() {}
  send() {}
  addEventListener(type, fn) { this.listeners.push(fn); }
  answer(status, data) { this.status = status; this.responseText = JSON.stringify(data); this.listeners.forEach(fn => fn.call(this)); }
}
const window = { XMLHttpRequest: XHR, easybusyHostApi: {}, easybusychat: { postMessage: m => events.push(JSON.parse(JSON.stringify(m))) } };
let dialogs = 0, history = [], card = {};
const fetched = [];
window.fetch = async (url, options) => {
  fetched.push({ url, auth: options.headers.Authorization });
  const data = url.includes('/calls?') ? history : card;
  return { ok: true, json: async () => data };
};
XHR.prototype.setRequestHeader = function () {};
const context = vm.createContext({
  window, document: { getElementById: () => container, querySelectorAll: () => Array(dialogs) },
  chatSettings: { generation: 7, companyId: 'company', accessToken: 'settings-token' }, chatAppRendered: true,
  isEasyBusyApiUrl: url => url.startsWith('https://api.easy-busy.cloud/'), scalarId: String,
  Date: class extends Date { static now() { return now; } },
  setTimeout: (fn, ms) => { timers.set(++nextTimer, { fn, ms }); return nextTimer; }, clearTimeout: id => timers.delete(id),
});
vm.runInContext(source, context);

const base = 'https://api.easy-busy.cloud/chats/v1/ViberPersonal/company/account/acc-1/';
const request = (method, url, status, data, body) => {
  const xhr = new XHR();
  xhr.open(method, url);
  xhr.send(body);
  xhr.answer(status, data);
};
const names = () => events.splice(0).map(e => e.event);

// Incoming offer: reported once, withdrawn when it disappears.
const offer = { id: 'o1', chatId: '42', name: 'Name', number: '+380', expiresAt: '2026-12-23T10:00:30Z' };
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [offer] });
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [offer] });
assert.equal(events[0].payload.chatId, '42');
assert.equal(events[0].payload.accountId, 'acc-1');
assert.deepEqual(names(), ['call_incoming']);
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [] });
assert.deepEqual(names(), ['call_offer_closed']);

// Answering here, connecting, hanging up.
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [{ ...offer, id: 'o2' }] });
request('POST', base + 'call/chat/42/start', 200, { id: 'c2' }, JSON.stringify({ incomingCallId: 'o2', offerSdp: 'sdp' }));
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [] });
assert.equal(events[1].payload.answeredHere, true);
assert.equal(events[1].payload.name, 'Name');
assert.ok(!JSON.stringify(events).includes('sdp'));
assert.deepEqual(names(), ['call_incoming', 'call_answered']);
const state = extra => request('GET', base + 'call/c2?iceAfter=3', 200, { id: 'c2', ...extra });
state({ state: 'connected', connectedAt: '2026-12-23T10:00:05Z' });
state({ state: 'connected', connectedAt: '2026-12-23T10:00:05Z' });
assert.deepEqual(names(), ['call_connected']);
state({ state: 'ended', connectedAt: '2026-12-23T10:00:05Z', endedAt: '2026-12-23T10:01:19Z', recordingState: 'processing' });
assert.equal(events[0].payload.durationSec, 74);
assert.deepEqual(names(), ['call_ended']);
state({ state: 'ended', recordingState: 'ready' });
assert.deepEqual(names(), ['call_recording']);

// Fires the pending summary timers (not the offer expiry ones) until the promises settle.
const settle = async () => {
  for (let round = 0; round < 5; round++) {
    for (const [id, timer] of [...timers]) if (timer.ms <= 6000) { timers.delete(id); timer.fn(); }
    await new Promise(resolve => setImmediate(resolve));
  }
};
const summaries = () => events.splice(0).filter(e => e.event === 'call_summary').map(e => e.payload);
(async () => {

// Outgoing call that the server forgets; unrelated routes and failures report nothing.
request('POST', base + 'call/chat/43/start', 200, { id: 'c3' }, '{}');
request('GET', base + 'call/c3', 404, {});
assert.equal(events[1].payload.durationSec, 0);
assert.deepEqual(names(), ['call_outgoing', 'call_ended']);
request('GET', base + 'call/settings', 200, [{ url: 'turn:x', credential: 'secret' }]);
request('GET', base + 'calls', 200, []);
request('POST', base + 'call/chat/43/start', 500, {}, '{}');
request('GET', 'https://other.example/chats/v1/x/y/account/z/call/1', 200, { state: 'ended' });
assert.deepEqual(names(), []);

// startCall: the plugin's context is found in the committed React tree.
const asked = [];
const calls = { requestCall: v => asked.push(JSON.parse(JSON.stringify(v))), busy: false, enabledAccounts: new Set(['11:acc-1']) };
const target = { provider: 'ViberPersonal', accountId: 'acc-1', chatId: '42', name: '' };
const start = extra => window.easybusyHostApi.startCall({ ...target, ...extra });
assert.equal(start(), 'not_supported');
container = { '__reactContainer$x': { stateNode: { current: { child: { sibling: { memoizedProps: { value: calls } } } } } } };
assert.equal(start(), 'shown');
assert.deepEqual(asked, [{ provider: 11, accountId: 'acc-1', chatId: '42', name: '42' }]);
assert.equal(start({ accountId: 'other' }), 'unavailable');
calls.busy = true;
assert.equal(start(), 'busy');

// Summaries of the calls above come from the history (oldest first) and the chat card.
timers.clear();
events.length = 0;

// Answered incoming call: history row, contact from the chat card, plugin's own header reused.
const api = new XHR();
api.open('GET', base + 'calls/incoming');
api.setRequestHeader('Authorization', 'plugin-token');
api.send();
api.answer(200, { enabled: true, offers: [{ ...offer, id: 'o5', expiresAt: '2026-12-23T10:02:00Z' }] });
request('POST', base + 'call/chat/42/start', 200, { id: 'c5' }, JSON.stringify({ incomingCallId: 'o5' }));
history = [{ id: 'old', chatId: 42, direction: 'incoming', state: 'missed', createdAt: '2026-12-01T00:00:00Z' },
  { id: 'c5', chatId: 42, direction: 'incoming', state: 'ended', number: '777', messageId: 'm5',
    createdAt: '2026-12-23T10:01:00Z', connectedAt: '2026-12-23T10:01:10.000Z', endedAt: '2026-12-23T10:01:31.700Z',
    recordingState: 'ready' }];
card = { title: 'Card Name', phoneNumber: '380000' };
request('GET', base + 'call/c5', 200, { id: 'c5', state: 'ended', connectedAt: '2026-12-23T10:01:10Z',
  endedAt: '2026-12-23T10:01:31.700Z', recordingState: 'ready' });
await settle();
let [summary] = summaries();
assert.deepEqual([summary.callId, summary.offerId, summary.result, summary.direction, summary.durationSec, summary.ringSec],
  ['c5', 'o5', 'answered', 'in', 21, 10]);
assert.deepEqual([summary.contactName, summary.contactPhone, summary.messageId, summary.hasRecording, summary.source],
  ['Card Name', '380000', 'm5', true, 'history']);
assert.ok(!('base' in summary));
assert.equal(fetched[0].url, base + 'calls?take=10000');
assert.equal(fetched[0].auth, 'plugin-token');
assert.equal(fetched[1].url, base + 'chat/42');

// Missed call: the offer id is not the call id, the row is found by chat and time.
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [{ ...offer, id: 'o6', expiresAt: '2026-12-23T10:03:00Z' }] });
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [] });
history = history.concat({ id: 'c6', chatId: 42, direction: 'incoming', state: 'missed', number: '777',
  createdAt: '2026-12-23T10:02:00Z', endedAt: '2026-12-23T10:02:04Z', recordingState: 'not_recorded' });
card = {};
await settle();
[summary] = summaries();
assert.deepEqual([summary.callId, summary.offerId, summary.result, summary.durationSec, summary.hasRecording],
  ['c6', 'o6', 'missed', 0, false]);
assert.equal(summary.contactPhone, '777');

// Telegram: "number" is a user id, never reported as a phone. Terminal state "missed" ends a call.
const tg = base.replace('ViberPersonal', 'Telegram');
history = [{ id: 't1', chatId: 72, direction: 'outgoing', state: 'missed', number: '72', createdAt: '2026-12-23T10:00:00Z' }];
request('GET', tg + 'call/t1', 200, { id: 't1', state: 'missed' });
await settle();
[summary] = summaries();
assert.equal(summary.result, 'no_answer');
assert.equal(summary.contactPhone, undefined);

// An incoming call over an open confirmation window is reported; the name of startCall is kept.
calls.busy = false;
dialogs = 1;
assert.equal(start({ name: 'Target' }), 'shown');
request('GET', base + 'calls/incoming', 200, { enabled: true, offers: [{ ...offer, id: 'o7' }] });
assert.deepEqual(names(), ['call_confirmation_closed', 'call_incoming']);
assert.equal(start({ name: 'Target' }), 'shown');
request('POST', base + 'call/chat/42/start', 200, { id: 'c8' }, '{}');
assert.equal(events.find(e => e.event === 'call_outgoing').payload.name, 'Target');
console.log('test-page-calls-prototype: OK');
})().catch(error => { console.error(error); process.exit(1); });
