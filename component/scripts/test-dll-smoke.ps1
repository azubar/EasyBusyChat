param(
    [Parameter(Mandatory=$true)][string]$Dll,
    [ValidateSet('x86_64-pc-windows-msvc','i686-pc-windows-msvc','x86_64-win7-windows-msvc','i686-win7-windows-msvc')]
    [string]$Target = 'x86_64-pc-windows-msvc',
    [string]$ExpectedVersion,
    [string]$ExpectedUI
)
$ErrorActionPreference = 'Stop'
$smokeRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
# The harness only needs the matching architecture; the tier-3 win7 targets have no prebuilt std.
$harnessTarget = $Target.Replace('-win7-', '-pc-')
$smokeOutput = Join-Path $smokeRoot "target/dll-smoke-$harnessTarget.exe"
if ($env:CARGO_TARGET_DIR) { $smokeOutput = Join-Path $env:CARGO_TARGET_DIR "dll-smoke-$harnessTarget.exe" }
New-Item -ItemType Directory -Force -Path (Split-Path $smokeOutput) | Out-Null
& rustc --edition=2021 --target $harnessTarget (Join-Path $PSScriptRoot 'dll-smoke.rs') -o $smokeOutput
if ($LASTEXITCODE -ne 0) { throw 'Smoke harness compilation failed' }
if ($Target -like '*-win7-*') {
    & node (Join-Path $PSScriptRoot 'check-win7-imports.cjs') $Dll
    if ($LASTEXITCODE -ne 0) { throw 'Windows 7 import check failed' }
}
if ($ExpectedVersion) { & $smokeOutput $Dll "$ExpectedUI" $ExpectedVersion }
elseif ($ExpectedUI) { & $smokeOutput $Dll $ExpectedUI } else { & $smokeOutput $Dll }
if ($LASTEXITCODE -ne 0) { throw 'DLL smoke test failed' }
