// Runs the actual compiled build script with invalid inputs; no UI is built.
const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const assert = require('node:assert/strict');
const root = path.resolve(__dirname, '..');
const targetRoot = path.resolve(root, process.env.CARGO_TARGET_DIR || 'target');
const buildRoot = path.join(targetRoot, 'debug/build');
const candidates = fs.readdirSync(buildRoot).filter(name => name.startsWith('easy_busy_chat_addin-'))
  .map(name => path.join(buildRoot, name, 'build-script-build.exe')).filter(p => fs.existsSync(p))
  .sort((a,b) => fs.statSync(b).mtimeMs - fs.statSync(a).mtimeMs);
assert.ok(candidates[0], 'Build the add-in in debug mode before checking build guards');
const out = path.join(targetRoot, 'build-guard-test');
fs.mkdirSync(out, { recursive: true });
const invalid = path.join(out, 'invalid.exe');
fs.writeFileSync(invalid, 'not an executable');
const wrongArch = path.join(out, 'x86-header.exe');
const header = Buffer.alloc(128);
header.write('MZ'); header.writeUInt32LE(64,60); header.write('PE\0\0',64); header.writeUInt16LE(0x014c,68);
fs.writeFileSync(wrongArch, header);
function reject(name, overrides, message) {
  const env = { ...process.env, CARGO_MANIFEST_DIR: path.join(root,'addin'), OUT_DIR: out,
    TARGET: 'x86_64-pc-windows-msvc', PROFILE: 'debug', EASYBUSYCHAT_SKIP_UI_BUILD:'0', EASYBUSYCHAT_UI_EXE:invalid, ...overrides };
  const result = spawnSync(candidates[0], [], { env, cwd: root, encoding:'utf8' });
  assert.equal(result.error, undefined);
  assert.notEqual(result.status, 0, name);
  assert.ok(result.stderr.includes(message), `${name}: unexpected diagnostic ${result.stderr}`);
  console.log('PASS '+name);
}
reject('release forbids placeholder', { PROFILE:'release', EASYBUSYCHAT_SKIP_UI_BUILD:'1' }, 'UI placeholder is forbidden');
reject('SKIP=0 still validates executable', {}, 'UI artifact is not an executable');
reject('x64 DLL rejects x86 UI', { EASYBUSYCHAT_UI_EXE:wrongArch }, 'UI artifact architecture does not match DLL');

// The embedded WebView2 runtime: guards of embed-webview2-runtime.ps1 and its overlay.
const embed = path.join(__dirname, 'embed-webview2-runtime.ps1');
const shell = spawnSync('pwsh', ['-NoProfile', '-Command', 'exit 0']).error ? 'powershell' : 'pwsh';
const runScript = (script, ...args) => spawnSync(shell,
  ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script, ...args], { encoding: 'utf8', cwd: root });
function runtimeFolder(name, browser) {
  const folder = path.join(out, name);
  fs.rmSync(folder, { recursive: true, force: true });
  fs.mkdirSync(path.join(folder, 'EBWebView/x64'), { recursive: true });
  for (const file of ['msedgewebview2.exe', 'msedge.dll', 'EBWebView/x64/EmbeddedBrowserWebView.dll']) {
    if (Buffer.isBuffer(browser)) fs.writeFileSync(path.join(folder, file), browser);
    else fs.copyFileSync(browser, path.join(folder, file));
  }
  return folder;
}
function rejectRuntime(name, runtime, message, ...extra) {
  const result = runScript(embed, '-Runtime', runtime, '-ValidateOnly', ...extra);
  assert.notEqual(result.status, 0, name);
  // PowerShell wraps and colours error text.
  const text = (result.stdout + result.stderr).replace(/\x1b\[[0-9;]*m/g, '').replace(/[\s|]+/g, '');
  assert.ok(text.includes(message.replace(/\s+/g, '')), `${name}: unexpected diagnostic ${result.stderr}`);
  console.log('PASS ' + name);
}
const x64Header = Buffer.from(header);
x64Header.writeUInt16LE(0x8664, 68);
rejectRuntime('runtime folder needs msedgewebview2.exe', path.join(root, 'scripts'), 'Expected one msedgewebview2.exe');
rejectRuntime('x64 DLL rejects x86 runtime', runtimeFolder('runtime-x86', header), 'architecture does not match');
rejectRuntime('unsigned runtime is rejected', runtimeFolder('runtime-unsigned', x64Header), 'No valid Microsoft signature');
const incomplete = runtimeFolder('runtime-incomplete', x64Header);
fs.rmSync(path.join(incomplete, 'msedge.dll'));
rejectRuntime('incomplete runtime is rejected', incomplete, 'msedge.dll is missing');
const noArchive = path.join(out, 'runtime.txt');
fs.writeFileSync(noArchive, 'x');
rejectRuntime('unknown runtime file type is rejected', noArchive, 'must be a folder');
// A genuine Microsoft-signed binary of another version, when one is installed.
const edge = path.join(process.env['ProgramFiles(x86)'] || '', 'Microsoft/EdgeWebView/Application');
const installed = (fs.existsSync(edge) ? fs.readdirSync(edge) : [])
  .filter(name => /^\d+\./.test(name) && !name.startsWith('109.')).map(name => path.join(edge, name, 'msedgewebview2.exe')).find(fs.existsSync);
if (installed) rejectRuntime('runtime other than 109 is rejected', runtimeFolder('runtime-new', installed), 'WebView2 109 is required');
else console.log('SKIP runtime other than 109 is rejected: no installed WebView2');

const releaseScript = runScript(path.join(__dirname, 'build-release.ps1'), '-Target', 'x86_64-pc-windows-msvc', '-WebView2Runtime', out);
assert.notEqual(releaseScript.status, 0);
assert.ok(releaseScript.stderr.includes('win7 targets'), releaseScript.stderr);
console.log('PASS regular targets reject an embedded runtime');

const packaged = path.join(out, 'packaged.dll');
const dll = ['debug', 'x86_64-pc-windows-msvc/debug'].map(name => path.join(targetRoot, name, 'EasyBusyChat.dll'))
  .find(fs.existsSync);
if (dll) {
  const result = runScript(embed, '-SelfTest', '-Dll', dll, '-Output', packaged);
  assert.equal(result.status, 0, result.stderr);
  const [plain, embedded] = [fs.readFileSync(dll), fs.readFileSync(packaged)];
  assert.ok(embedded.subarray(0, plain.length).equals(plain), 'the DLL itself is unchanged');
  assert.equal(embedded.toString('latin1', plain.length, plain.length + 16), 'EBC-WEBVIEW2-RT1');
  const twice = runScript(embed, '-SelfTest', '-Dll', packaged, '-Output', path.join(out, 'twice.dll'));
  assert.notEqual(twice.status, 0, 'a second runtime must be rejected');
  console.log('PASS runtime overlay is appended once and leaves the DLL unchanged');
  // The DLL side of the format: the unit test unpacks this very file.
  const unpack = spawnSync('cargo', ['test', '--locked', '--package', 'easy_busy_chat_addin', 'packaged_dll_unpacks'],
    { cwd: root, encoding: 'utf8', env: { ...process.env, EASYBUSYCHAT_SKIP_UI_BUILD: '1', EASYBUSYCHAT_TEST_PACKAGED_DLL: packaged } });
  assert.equal(unpack.status, 0, unpack.stdout + unpack.stderr);
  assert.ok(unpack.stdout.includes('packaged_dll_unpacks ... ok'), unpack.stdout);
  console.log('PASS packaged DLL unpacks its runtime');
} else console.log('SKIP runtime overlay: build the x64 add-in in debug mode first');
