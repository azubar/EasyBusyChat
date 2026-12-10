// Keep the supported component build policy consistent across local builds and CI.
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const root = path.resolve(__dirname, '..');
const read = name => fs.readFileSync(path.join(root, name), 'utf8');
const config = JSON.parse(read('ui/tauri.conf.json'));
const version = file => read(file).match(/^version\s*=\s*"([^"]+)"/m)?.[1];
assert.equal(version('addin/Cargo.toml'), config.version, 'DLL and Tauri versions differ');
assert.equal(version('ui/Cargo.toml'), config.version, 'UI and Tauri versions differ');
assert.match(read('.cargo/config.toml'), /target-feature=\+crt-static/, 'Static CRT must be enabled');
assert.match(read('ui/Cargo.toml'), /^tauri\s*=.*"devtools"/m, 'Release DevTools feature must be enabled');
for (const window of config.app.windows) {
  assert.equal(window.useHttpsScheme, true, 'HTTPS origin must be enabled');
  assert.equal(window.devtools, true, 'DevTools must be enabled');
  assert.equal(window.dataDirectory, undefined, 'Authentication profile must be assigned at runtime');
}
// CSP: the only policy source is app.security.csp (Tauri sends it as a header; no <meta> CSP).
const csp = new Map(config.app.security.csp.split(';').map(s => s.trim()).filter(Boolean)
  .map(s => { const [name, ...sources] = s.split(/\s+/); return [name, sources]; }));
const index = read('ui/frontend/index.html');
assert.doesNotMatch(index, /http-equiv\s*=\s*["']?content-security-policy/i, 'No second CSP in <meta>');
// An inline <style> would get a Tauri hash in style-src, and a hash makes the browser ignore
// 'unsafe-inline' — the remote plugin's dynamically created <style> elements would be blocked.
assert.doesNotMatch(index, /<style[\s>]/i, 'Page styles must stay in an external CSS file');
assert.ok(fs.existsSync(path.join(root, 'ui/frontend/app.css')), 'ui/frontend/app.css is missing');
for (const [name, sources] of csp) {
  for (const bad of ['*', 'http:', 'https:', 'wss:', 'ws:']) {
    if (name === 'img-src' && bad === 'https:') continue; // avatars/attachments from messenger CDNs
    assert.ok(!sources.includes(bad), `${name} must not allow ${bad}`);
  }
  if (name !== 'style-src') assert.ok(!sources.includes("'unsafe-inline'"), `${name}: 'unsafe-inline' is limited to style-src`);
}
assert.deepEqual(csp.get('default-src'), ["'self'", 'data:']);
assert.ok(csp.get('style-src').includes("'unsafe-inline'"), "style-src needs 'unsafe-inline' for the plugin's dynamic <style>");
assert.ok(csp.get('connect-src').includes('ipc:') && csp.get('connect-src').includes('https://ipc.localhost'),
  'connect-src must allow the Tauri IPC (https://ipc.localhost with useHttpsScheme)');

// Minimal CSP host-source matcher (scheme + host, default port) for the allow/deny table below.
function allows(directive, url) {
  const u = new URL(url);
  return (csp.get(directive) || []).some(source => {
    const m = /^([a-z]+):\/\/(\*\.)?([^/:]+)$/.exec(source);
    if (!m || m[1] !== u.protocol.slice(0, -1) || u.port) return false;
    return m[2] ? u.hostname.endsWith('.' + m[3]) : u.hostname === m[3];
  });
}
const OWN = ['easy-busy.chat', 'console.easy-busy.chat', 'a.b.easy-busy.chat',
  'easy-busy.cloud', 'api.easy-busy.cloud', 'chats.easy-busy.cloud', 'analytics.easy-busy.cloud',
  'easy-busy.com', 'app.easy-busy.com', 'a.b.easy-busy.com'];
const FOREIGN = ['https://evil-easy-busy.chat', 'https://easy-busy.chat.evil.example', 'https://easy-busy.cloud.example',
  'http://api.easy-busy.cloud', 'http://easy-busy.chat', 'https://api.easy-busy.cloud:8443', 'https://example.com',
  'ws://api.easy-busy.cloud', 'wss://example.com', 'https://ipc.localhost.example',
  'https://evil-easy-busy.com', 'https://easy-busy.com.evil.example', 'http://easy-busy.com', 'https://easy-busy.co'];
for (const host of OWN) {
  for (const directive of ['connect-src', 'script-src', 'style-src', 'font-src', 'media-src', 'frame-src'])
    assert.ok(allows(directive, `https://${host}/x`), `${directive} must allow https://${host}`);
  assert.ok(allows('connect-src', `wss://${host}/hub`), `connect-src must allow wss://${host}`);
}
for (const url of FOREIGN)
  for (const directive of ['connect-src', 'script-src', 'style-src', 'font-src', 'media-src', 'frame-src'])
    assert.ok(!allows(directive, url), `${directive} must block ${url}`);
assert.ok(allows('connect-src', 'https://ipc.localhost/get_config'));
assert.ok(allows('frame-src', 'https://www.youtube.com/embed/x'));
assert.ok(allows('script-src', 'https://unpkg.com/react@18.3.1/umd/react.production.min.js'));
// Emoji picker data (emoji-mart) is JSON from jsDelivr: fetch only, never scripts.
assert.ok(allows('connect-src', 'https://cdn.jsdelivr.net/npm/@emoji-mart/data@latest/sets/15/native.json'));
assert.ok(!allows('script-src', 'https://cdn.jsdelivr.net/npm/x.js'), 'jsDelivr must not serve scripts');
// The PDF viewer starts pdf.js from a blob: worker; blob: stays out of script-src.
assert.deepEqual(csp.get('worker-src'), ["'self'", 'blob:']);
assert.ok(!csp.get('script-src').includes('blob:'), 'script-src must not allow blob:');

// The remote plugin runs in the app origin but gets only the two page commands; no remote URLs.
const capability = JSON.parse(read('ui/capabilities/default.json'));
assert.deepEqual(capability.permissions, ['allow-on-webview-message', 'allow-get-config']);
assert.equal(capability.remote, undefined, 'Remote pages must not get IPC permissions');
console.log(`PASS: ${config.version} default policy: static CRT, HTTPS, CSP (IPC, easy-busy.chat/.cloud/.com roots and subdomains, foreign origins blocked), DevTools`);
