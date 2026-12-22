// Checks that a Windows 7 build (x86_64-win7 / i686-win7) does not statically import Win8+ APIs.
// Dependency-free PE32/PE32+ parser: lists static and delay-load imports (DLL!function, #ordinal).
//
//   node scripts/check-win7-imports.cjs [--list] <file.exe|file.dll>...   exit 0 = pass, 1 = violations
//   node scripts/check-win7-imports.cjs --self-test                         parser self-test
//
// A delay-loaded import is resolved on first call, so a Win8+ function there is only acceptable
// when the binary handles the failure: the UI installs a delay-load hook that stubs
// advapi32!EventSetInformation (see ui/build.rs and ui/src/main.rs). Because advapi32 is delay
// loaded as a whole, every advapi32 import of the UI is listed so a reviewer can see them.
'use strict';
const fs = require('node:fs');
const path = require('node:path');

// Functions missing on Windows 7 / Server 2008 R2 (exported from Windows 8 or later).
const BANNED_FUNCTIONS = [
  'GetSystemTimePreciseAsFileTime', 'WaitOnAddress', 'WakeByAddressSingle', 'WakeByAddressAll',
  'ProcessPrng', 'SetThreadDescription', 'GetThreadDescription', 'GetDpiForWindow', 'GetDpiForSystem',
  'SetProcessDpiAwarenessContext', 'AdjustWindowRectExForDpi', 'CreateFile2', 'EventSetInformation',
  'GetSystemMetricsForDpi', 'EnableNonClientDpiScaling', 'SetThreadDpiAwarenessContext',
  'GetThreadDpiAwarenessContext', 'GetDpiForMonitor', 'SetProcessDpiAwareness',
  'GetCurrentThreadStackLimits', 'SetThreadInformation', 'GetThreadInformation',
  'GetProcessMitigationPolicy', 'SetProcessMitigationPolicy', 'PrefetchVirtualMemory', 'CreateFileMappingFromApp',
  'MapViewOfFileFromApp', 'VirtualAllocFromApp', 'RoInitialize', 'RoGetActivationFactory',
  'WindowsCreateString', 'WindowsDeleteString', 'GetCurrentPackageId', 'GetCurrentPackageFullName',
  // Pointer input (user32, Windows 8).
  'GetPointerType', 'GetPointerInfo', 'GetPointerInfoHistory', 'GetPointerFrameInfo', 'GetPointerFrameInfoHistory',
  'GetPointerTouchInfo', 'GetPointerTouchInfoHistory', 'GetPointerFrameTouchInfo', 'GetPointerFrameTouchInfoHistory',
  'GetPointerPenInfo', 'GetPointerPenInfoHistory', 'GetPointerFramePenInfo', 'GetPointerFramePenInfoHistory',
  'GetPointerCursorId', 'GetPointerDevice', 'GetPointerDevices', 'GetPointerDeviceProperties', 'GetPointerDeviceRects',
  'GetPointerDeviceCursors', 'GetPointerInputTransform', 'EnableMouseInPointer', 'IsMouseInPointerEnabled',
  'InitializeTouchInjection', 'InjectTouchInput',
  // pathcch (Windows 8); every PathCch* name is also matched by prefix below.
  'PathAllocCanonicalize', 'PathAllocCombine', 'PathIsUNCEx',
  // Other Windows 8 - 11 functions of kernel32, winhttp, bcrypt and ole32.
  'GetOverlappedResultEx', 'CopyFile2', 'GetFirmwareType', 'IsWow64Process2', 'GetMachineTypeAttributes',
  'CreatePseudoConsole', 'ResizePseudoConsole', 'ClosePseudoConsole', 'GetTempPath2W', 'VirtualAlloc2', 'MapViewOfFile3',
  'DiscardVirtualMemory', 'OfferVirtualMemory', 'ReclaimVirtualMemory', 'SetProcessInformation', 'GetProcessInformation',
  'WinHttpCreateProxyResolver', 'WinHttpGetProxyForUrlEx', 'WinHttpGetProxyResult', 'WinHttpWebSocketCompleteUpgrade',
  'BCryptHash', 'CoIncrementMTAUsage', 'CoDecrementMTAUsage',
  // Windows 7 has these only with KB2533623.
  'SetDefaultDllDirectories', 'AddDllDirectory', 'RemoveDllDirectory',
];
const BANNED_FUNCTION_PREFIXES = ['pathcch'];
// Libraries that do not exist on Windows 7 at all. (bcryptprimitives.dll does exist there; only
// its ProcessPrng export is Windows 8+, which BANNED_FUNCTIONS covers.)
const BANNED_DLLS = [
  'api-ms-win-core-synch-l1-2-0.dll', 'shcore.dll',
  'api-ms-win-core-winrt-l1-1-0.dll', 'api-ms-win-core-winrt-string-l1-1-0.dll',
  'combase.dll', 'dcomp.dll', 'coremessaging.dll', 'wincorlib.dll',
  // Not part of a clean Windows 7: the CRT has to be linked statically.
  'ucrtbase.dll', 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll',
];
// API sets (api-ms-win-*, ext-ms-win-*) are flagged unless listed here. Kept deliberately short:
// only l1-1-0 core sets of the Windows 7 SP1 API set schema. The UCRT sets (api-ms-win-crt-*)
// need KB2999226 on Windows 7 and are therefore not allowed.
const ALLOWED_API_SETS = [
  'api-ms-win-core-synch-l1-1-0.dll', 'api-ms-win-core-processthreads-l1-1-0.dll',
  'api-ms-win-core-handle-l1-1-0.dll', 'api-ms-win-core-heap-l1-1-0.dll',
  'api-ms-win-core-errorhandling-l1-1-0.dll', 'api-ms-win-core-libraryloader-l1-1-0.dll',
  'api-ms-win-core-sysinfo-l1-1-0.dll', 'api-ms-win-core-file-l1-1-0.dll',
  'api-ms-win-core-memory-l1-1-0.dll', 'api-ms-win-core-string-l1-1-0.dll',
];
// Delay-loaded Win8+ functions that the binary handles itself (DLL!function, lower-case DLL).
const ALLOWED_DELAY_LOADED = ['advapi32.dll!EventSetInformation'];
const MAX_OS_VERSION = [6, 1];

const bannedFunctions = new Set(BANNED_FUNCTIONS.map(name => name.toLowerCase()));
const bannedDlls = new Set(BANNED_DLLS);
const allowedApiSets = new Set(ALLOWED_API_SETS);
const isApiSet = dll => dll.startsWith('api-ms-win-') || dll.startsWith('ext-ms-win-');
const dllMissingOnWin7 = dll => bannedDlls.has(dll) || (isApiSet(dll) && !allowedApiSets.has(dll));
const functionMissingOnWin7 = name => {
  if (name === null) return false;
  const lower = name.toLowerCase();
  return bannedFunctions.has(lower) || BANNED_FUNCTION_PREFIXES.some(prefix => lower.startsWith(prefix));
};
const allowedDelay = new Set(ALLOWED_DELAY_LOADED.map(name => name.toLowerCase()));

const MACHINES = { 0x014c: 'x86', 0x8664: 'x64', 0xaa64: 'arm64' };

function parsePe(buf) {
  const fail = message => { throw new Error(`not a valid PE image: ${message}`); };
  if (buf.length < 64 || buf.toString('latin1', 0, 2) !== 'MZ') fail('missing MZ header');
  const peOffset = buf.readUInt32LE(60);
  if (peOffset + 24 > buf.length || buf.toString('latin1', peOffset, peOffset + 4) !== 'PE\0\0') fail('missing PE signature');
  const coff = peOffset + 4;
  const machine = buf.readUInt16LE(coff);
  const sectionCount = buf.readUInt16LE(coff + 2);
  const optionalSize = buf.readUInt16LE(coff + 16);
  const opt = coff + 20;
  if (opt + optionalSize > buf.length || optionalSize < 2) fail('truncated optional header');
  const magic = buf.readUInt16LE(opt);
  if (magic !== 0x10b && magic !== 0x20b) fail(`unknown optional header magic 0x${magic.toString(16)}`);
  const pe32Plus = magic === 0x20b;
  // Must reach up to and including NumberOfRvaAndSizes.
  if (optionalSize < (pe32Plus ? 112 : 96)) fail('truncated optional header');
  const imageBase = pe32Plus ? buf.readBigUInt64LE(opt + 24) : BigInt(buf.readUInt32LE(opt + 28));
  const osVersion = [buf.readUInt16LE(opt + 40), buf.readUInt16LE(opt + 42)];
  const subsystemVersion = [buf.readUInt16LE(opt + 48), buf.readUInt16LE(opt + 50)];
  const dirCountOffset = opt + (pe32Plus ? 108 : 92);
  const dirCount = buf.readUInt32LE(dirCountOffset);
  const directory = index => {
    if (index >= dirCount) return { rva: 0, size: 0 };
    const at = dirCountOffset + 4 + index * 8;
    if (at + 8 > opt + optionalSize) return { rva: 0, size: 0 };
    return { rva: buf.readUInt32LE(at), size: buf.readUInt32LE(at + 4) };
  };
  const sections = [];
  const sectionTable = opt + optionalSize;
  for (let i = 0; i < sectionCount; i++) {
    const at = sectionTable + i * 40;
    if (at + 40 > buf.length) fail('truncated section table');
    sections.push({
      virtualSize: buf.readUInt32LE(at + 8), virtualAddress: buf.readUInt32LE(at + 12),
      rawSize: buf.readUInt32LE(at + 16), rawPointer: buf.readUInt32LE(at + 20),
    });
  }
  const offsetOf = rva => {
    for (const s of sections) {
      const span = Math.max(s.virtualSize, s.rawSize);
      if (rva >= s.virtualAddress && rva < s.virtualAddress + span) {
        const offset = s.rawPointer + (rva - s.virtualAddress);
        if (rva - s.virtualAddress >= s.rawSize || offset >= buf.length) fail(`RVA 0x${rva.toString(16)} is not backed by file data`);
        return offset;
      }
    }
    fail(`RVA 0x${rva.toString(16)} is outside all sections`);
  };
  const cString = rva => {
    const start = offsetOf(rva);
    const end = buf.indexOf(0, start);
    if (end < 0) fail('unterminated string');
    return buf.toString('latin1', start, end);
  };
  const thunkSize = pe32Plus ? 8 : 4;
  const readThunks = (rva, dll, vaBased) => {
    const result = [];
    if (!rva) return result;
    let at = offsetOf(rva);
    for (let guard = 0; guard < 65536; guard++, at += thunkSize) {
      if (at + thunkSize > buf.length) fail('truncated thunk table');
      const value = pe32Plus ? buf.readBigUInt64LE(at) : BigInt(buf.readUInt32LE(at));
      if (value === 0n) return result;
      const ordinalFlag = pe32Plus ? 1n << 63n : 1n << 31n;
      if (value & ordinalFlag) {
        result.push({ dll, name: null, ordinal: Number(value & 0xffffn) });
      } else {
        let hintRva = value & 0x7fffffffn;
        if (vaBased) hintRva -= imageBase;
        result.push({ dll, name: cString(Number(hintRva) + 2), ordinal: null });
      }
    }
    fail('unterminated thunk table');
  };

  const imports = [];
  const importDir = directory(1);
  if (importDir.rva) {
    let at = offsetOf(importDir.rva);
    for (;; at += 20) {
      if (at + 20 > buf.length) fail('truncated import directory');
      const lookup = buf.readUInt32LE(at);
      const timeDateStamp = buf.readUInt32LE(at + 4);
      const nameRva = buf.readUInt32LE(at + 12);
      const firstThunk = buf.readUInt32LE(at + 16);
      if (!lookup && !nameRva && !firstThunk) break;
      // Old-style bound import: FirstThunk holds resolved addresses, the names are gone.
      if (!lookup && timeDateStamp) fail(`bound import descriptor without OriginalFirstThunk at 0x${at.toString(16)}`);
      const dll = cString(nameRva).toLowerCase();
      imports.push(...readThunks(lookup || firstThunk, dll, false));
    }
  }
  const delayImports = [];
  const delayDir = directory(13);
  if (delayDir.rva) {
    let at = offsetOf(delayDir.rva);
    for (;; at += 32) {
      if (at + 32 > buf.length) fail('truncated delay-load directory');
      const attributes = buf.readUInt32LE(at);
      const nameRva = buf.readUInt32LE(at + 4);
      const nameTable = buf.readUInt32LE(at + 16);
      if (!nameRva && !nameTable) break;
      // Attribute bit 0 clear: legacy descriptor with virtual addresses instead of RVAs.
      const vaBased = (attributes & 1) === 0;
      const toRva = value => (vaBased ? Number(BigInt(value) - imageBase) : value);
      const dll = cString(toRva(nameRva)).toLowerCase();
      delayImports.push(...readThunks(nameTable ? toRva(nameTable) : 0, dll, vaBased));
    }
  }
  return {
    format: pe32Plus ? 'PE32+' : 'PE32', machine: MACHINES[machine] || `0x${machine.toString(16)}`,
    osVersion, subsystemVersion, imports, delayImports,
  };
}

const label = entry => `${entry.dll}!${entry.name === null ? `#${entry.ordinal} (ordinal)` : entry.name}`;
const versionAbove = ([major, minor], [maxMajor, maxMinor]) => major > maxMajor || (major === maxMajor && minor > maxMinor);

function win7Violations(info) {
  const violations = [];
  for (const entry of info.imports) {
    if (dllMissingOnWin7(entry.dll)) violations.push(`static import from a library missing on Windows 7: ${label(entry)}`);
    else if (functionMissingOnWin7(entry.name)) violations.push(`static import of a Windows 8+ function: ${label(entry)}`);
  }
  for (const entry of info.delayImports) {
    const key = `${entry.dll}!${entry.name ?? ''}`.toLowerCase();
    if (allowedDelay.has(key)) continue;
    if (dllMissingOnWin7(entry.dll)) violations.push(`delay-loaded import from a library missing on Windows 7: ${label(entry)}`);
    else if (functionMissingOnWin7(entry.name)) violations.push(`delay-loaded Windows 8+ function without a failure hook: ${label(entry)}`);
  }
  if (versionAbove(info.osVersion, MAX_OS_VERSION)) violations.push(`MajorOperatingSystemVersion ${info.osVersion.join('.')} is above 6.1`);
  if (versionAbove(info.subsystemVersion, MAX_OS_VERSION)) violations.push(`MajorSubsystemVersion ${info.subsystemVersion.join('.')} is above 6.1`);
  return violations;
}

function report(file, { list }) {
  const info = parsePe(fs.readFileSync(file));
  const violations = win7Violations(info);
  console.log(`${file}: ${info.format} ${info.machine}, OS ${info.osVersion.join('.')}, subsystem ${info.subsystemVersion.join('.')}`);
  const byDll = new Map();
  for (const entry of info.imports) byDll.set(entry.dll, (byDll.get(entry.dll) || 0) + 1);
  console.log(`  static imports: ${info.imports.length} from ${byDll.size} libraries`);
  for (const [dll, count] of [...byDll].sort()) {
    console.log(`    ${dll} (${count})`);
    if (list) for (const entry of info.imports.filter(e => e.dll === dll)) console.log(`      ${label(entry)}`);
  }
  console.log(`  delay-load imports: ${info.delayImports.length}`);
  for (const entry of info.delayImports) {
    const key = `${entry.dll}!${entry.name ?? ''}`.toLowerCase();
    console.log(`    ${label(entry)}${allowedDelay.has(key) ? '  [Win8+, stubbed by the delay-load hook]' : ''}`);
  }
  for (const violation of violations) console.log(`  VIOLATION: ${violation}`);
  console.log(violations.length ? `FAIL: ${file}: ${violations.length} Windows 7 violation(s)` : `PASS: ${file}: no Windows 8+ static imports`);
  return violations.length === 0;
}

// --- self-test: synthetic PE32 and PE32+ images, plus a system DLL when available ---
function buildSyntheticPe({ pe32Plus, staticImports, delayImports, osVersion = [6, 1], legacyDelay = false }) {
  const SECTION_RVA = 0x1000;
  const FILE_ALIGN = 0x200;
  const imageBase = pe32Plus ? 0x140000000n : 0x400000n;
  const thunk = pe32Plus ? 8 : 4;
  const data = Buffer.alloc(0x4000);
  let cursor = 0;
  const alloc = size => { const at = cursor; cursor += size; cursor = (cursor + 7) & ~7; return at; };
  const putString = text => { const at = alloc(text.length + 1); data.write(text, at, 'latin1'); return SECTION_RVA + at; };
  const putHintName = name => { const at = alloc(name.length + 3); data.write(name, at + 2, 'latin1'); return SECTION_RVA + at; };
  const putThunks = (entries, vaBased) => {
    const at = alloc((entries.length + 1) * thunk);
    entries.forEach((entry, i) => {
      let value = typeof entry === 'number'
        ? (pe32Plus ? (1n << 63n) : (1n << 31n)) | BigInt(entry)
        : BigInt(putHintName(entry)) + (vaBased ? imageBase : 0n);
      if (pe32Plus) data.writeBigUInt64LE(value, at + i * thunk); else data.writeUInt32LE(Number(value), at + i * thunk);
    });
    return SECTION_RVA + at;
  };
  const group = list => { const map = new Map(); for (const [dll, fn] of list) map.set(dll, [...(map.get(dll) || []), fn]); return [...map]; };
  const staticGroups = group(staticImports);
  const importDesc = alloc((staticGroups.length + 1) * 20);
  staticGroups.forEach(([dll, fns], i) => {
    const at = importDesc + i * 20;
    data.writeUInt32LE(putThunks(fns, false), at);
    data.writeUInt32LE(putString(dll), at + 12);
    data.writeUInt32LE(putThunks(fns, false), at + 16);
  });
  const delayGroups = group(delayImports);
  const delayDesc = alloc((delayGroups.length + 1) * 32);
  delayGroups.forEach(([dll, fns], i) => {
    const at = delayDesc + i * 32;
    const va = rva => (legacyDelay ? Number(BigInt(rva) + imageBase) : rva);
    data.writeUInt32LE(legacyDelay ? 0 : 1, at);
    data.writeUInt32LE(va(putString(dll)), at + 4);
    data.writeUInt32LE(va(putThunks(fns, legacyDelay)), at + 16);
  });
  const optionalSize = pe32Plus ? 240 : 224;
  const headers = Buffer.alloc(FILE_ALIGN);
  headers.write('MZ', 0, 'latin1');
  headers.writeUInt32LE(0x40, 60);
  headers.write('PE\0\0', 0x40, 'latin1');
  const coff = 0x44;
  headers.writeUInt16LE(pe32Plus ? 0x8664 : 0x014c, coff);
  headers.writeUInt16LE(1, coff + 2);
  headers.writeUInt16LE(optionalSize, coff + 16);
  const opt = coff + 20;
  headers.writeUInt16LE(pe32Plus ? 0x20b : 0x10b, opt);
  if (pe32Plus) headers.writeBigUInt64LE(imageBase, opt + 24); else headers.writeUInt32LE(Number(imageBase), opt + 28);
  headers.writeUInt16LE(osVersion[0], opt + 40);
  headers.writeUInt16LE(osVersion[1], opt + 42);
  headers.writeUInt16LE(osVersion[0], opt + 48);
  headers.writeUInt16LE(osVersion[1], opt + 50);
  const dirs = opt + (pe32Plus ? 108 : 92);
  headers.writeUInt32LE(16, dirs);
  headers.writeUInt32LE(SECTION_RVA + importDesc, dirs + 4 + 1 * 8);
  headers.writeUInt32LE((staticGroups.length + 1) * 20, dirs + 4 + 1 * 8 + 4);
  if (delayGroups.length) {
    headers.writeUInt32LE(SECTION_RVA + delayDesc, dirs + 4 + 13 * 8);
    headers.writeUInt32LE((delayGroups.length + 1) * 32, dirs + 4 + 13 * 8 + 4);
  }
  const section = opt + optionalSize;
  headers.write('.rdata', section, 'latin1');
  headers.writeUInt32LE(data.length, section + 8);
  headers.writeUInt32LE(SECTION_RVA, section + 12);
  headers.writeUInt32LE(data.length, section + 16);
  headers.writeUInt32LE(FILE_ALIGN, section + 20);
  return Buffer.concat([headers, data]);
}

function selfTest() {
  const assert = require('node:assert/strict');
  for (const pe32Plus of [false, true]) {
    // Legacy (VA-based) delay descriptors only exist in 32-bit images.
    for (const legacyDelay of pe32Plus ? [false] : [false, true]) {
      const kind = `${pe32Plus ? 'PE32+' : 'PE32'}${legacyDelay ? ' (legacy delay descriptors)' : ''}`;
      const good = parsePe(buildSyntheticPe({
        pe32Plus, legacyDelay,
        staticImports: [['KERNEL32.dll', 'GetSystemTimeAsFileTime'], ['ws2_32.dll', 115], ['KERNEL32.dll', 'CreateFileW'],
          ['api-ms-win-core-synch-l1-1-0.dll', 'InitializeCriticalSectionEx'], ['bcryptprimitives.dll', 'SystemFunction036']],
        delayImports: [['ADVAPI32.dll', 'EventSetInformation'], ['ADVAPI32.dll', 'RegOpenKeyExW']],
      }));
      assert.equal(good.format, pe32Plus ? 'PE32+' : 'PE32', kind);
      assert.deepEqual(good.imports.map(label), [
        'kernel32.dll!GetSystemTimeAsFileTime', 'kernel32.dll!CreateFileW', 'ws2_32.dll!#115 (ordinal)',
        'api-ms-win-core-synch-l1-1-0.dll!InitializeCriticalSectionEx', 'bcryptprimitives.dll!SystemFunction036',
      ], kind);
      assert.deepEqual(good.delayImports.map(label), ['advapi32.dll!EventSetInformation', 'advapi32.dll!RegOpenKeyExW'], kind);
      assert.deepEqual(win7Violations(good), [], kind);

      const bad = parsePe(buildSyntheticPe({
        pe32Plus, legacyDelay, osVersion: [6, 2],
        staticImports: [['kernel32.dll', 'GetSystemTimePreciseAsFileTime'], ['api-ms-win-core-synch-l1-2-0.dll', 'WaitOnAddress'],
          ['bcryptprimitives.dll', 'ProcessPrng'], ['advapi32.dll', 'EventSetInformation'],
          ['api-ms-win-core-path-l1-1-0.dll', 'PathCchCombine'], ['api-ms-win-crt-runtime-l1-1-0.dll', '_initterm'],
          ['kernel32.dll', 'GetCurrentPackageId'], ['user32.dll', 'GetPointerType'], ['kernelbase.dll', 'PathCchAppend'],
          ['VCRUNTIME140.dll', 'memcpy'], ['kernel32.dll', 'AddDllDirectory']],
        delayImports: [['user32.dll', 'GetDpiForWindow'], ['ext-ms-win-ntuser-window-l1-1-0.dll', 'GetWindowLongW']],
      }));
      const violations = win7Violations(bad);
      for (const expected of ['kernel32.dll!GetSystemTimePreciseAsFileTime', 'api-ms-win-core-synch-l1-2-0.dll!WaitOnAddress',
        'static import of a Windows 8+ function: bcryptprimitives.dll!ProcessPrng',
        'static import of a Windows 8+ function: advapi32.dll!EventSetInformation',
        'library missing on Windows 7: api-ms-win-core-path-l1-1-0.dll!PathCchCombine',
        'library missing on Windows 7: api-ms-win-crt-runtime-l1-1-0.dll!_initterm',
        'Windows 8+ function: kernel32.dll!GetCurrentPackageId', 'Windows 8+ function: user32.dll!GetPointerType',
        'Windows 8+ function: kernelbase.dll!PathCchAppend',
        'library missing on Windows 7: vcruntime140.dll!memcpy', 'Windows 8+ function: kernel32.dll!AddDllDirectory',
        'delay-loaded Windows 8+ function without a failure hook: user32.dll!GetDpiForWindow',
        'delay-loaded import from a library missing on Windows 7: ext-ms-win-ntuser-window-l1-1-0.dll!GetWindowLongW',
        'MajorOperatingSystemVersion 6.2', 'MajorSubsystemVersion 6.2']) {
        assert.ok(violations.some(v => v.includes(expected)), `${kind}: expected violation ${expected} in ${violations.join('; ')}`);
      }
      assert.equal(violations.length, 15, kind);

      // Malformed headers are parse errors, not a pass.
      const goodImage = () => buildSyntheticPe({ pe32Plus, legacyDelay, staticImports: [['kernel32.dll', 'CreateFileW']], delayImports: [] });
      const short = goodImage();
      short.writeUInt16LE(pe32Plus ? 110 : 94, 0x44 + 16);
      assert.throws(() => parsePe(short), /truncated optional header/, kind);
      // The first import descriptor starts the section data (file offset 0x200).
      const bound = goodImage();
      bound.writeUInt32LE(0, 0x200);
      bound.writeUInt32LE(0x12345678, 0x204);
      assert.throws(() => parsePe(bound), /bound import descriptor without OriginalFirstThunk/, kind);
    }
  }
  assert.throws(() => parsePe(Buffer.from('not an executable')), /not a valid PE image/);
  const systemDll = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'kernel32.dll');
  if (fs.existsSync(systemDll)) {
    const info = parsePe(fs.readFileSync(systemDll));
    assert.ok(info.imports.length > 0, 'system kernel32.dll has imports');
    assert.ok(info.imports.every(entry => entry.dll.endsWith('.dll') && (entry.name || entry.ordinal !== null)));
    console.log(`PASS: parsed ${systemDll}: ${info.format}, ${info.imports.length} static, ${info.delayImports.length} delay-load imports`);
  }
  console.log('PASS: check-win7-imports self-test (PE32/PE32+, ordinals, delay-load, API sets, OS version, malformed headers)');
}

function main(argv) {
  if (argv.includes('--self-test')) { selfTest(); return 0; }
  const list = argv.includes('--list');
  const files = argv.filter(arg => !arg.startsWith('--'));
  if (!files.length) {
    console.error('usage: node scripts/check-win7-imports.cjs [--list] <file>... | --self-test');
    return 2;
  }
  let ok = true;
  for (const file of files) {
    try {
      ok = report(file, { list }) && ok;
    } catch (error) {
      console.error(`FAIL: ${file}: ${error.message}`);
      ok = false;
    }
  }
  return ok ? 0 : 1;
}

module.exports = { parsePe, win7Violations, buildSyntheticPe };
if (require.main === module) process.exitCode = main(process.argv.slice(2));
