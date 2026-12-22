param(
    [ValidateSet('x86_64-pc-windows-msvc', 'i686-pc-windows-msvc', 'x86_64-win7-windows-msvc', 'i686-win7-windows-msvc')]
    [string]$Target = 'x86_64-pc-windows-msvc',
    [string]$SigningThumbprint,
    [string]$OutputRoot = 'target',
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    # Win7 targets only: also builds EasyBusyChat-WebView2.dll with this WebView2 109 runtime
    # (folder, .cab or installer .exe; see embed-webview2-runtime.ps1).
    [string]$WebView2Runtime
)
$ErrorActionPreference = 'Stop'
$buildRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$artifactRoot = if ([IO.Path]::IsPathRooted($OutputRoot)) { $OutputRoot } else { Join-Path $buildRoot $OutputRoot }
$uiTargetRoot = Join-Path $artifactRoot 'ui_target'
# Windows 7 / Server 2008 R2 targets are tier 3: std is rebuilt from source on a pinned nightly.
$win7Toolchain = 'nightly-2026-11-20'
$isWin7 = $Target -like '*-win7-*'
$cargoPrefix = @()
$cargoArgs = @('--locked')
if ($WebView2Runtime) {
    if (-not $isWin7) { throw '-WebView2Runtime is only supported for the win7 targets' }
    $WebView2Runtime = (Resolve-Path -LiteralPath $WebView2Runtime).Path
}
$previousExe = $env:EASYBUSYCHAT_UI_EXE
$previousSkip = $env:EASYBUSYCHAT_SKIP_UI_BUILD

function Get-LockPackages([string]$Path) {
    # "name version source" of every [[package]] in a Cargo.lock.
    $packages = [Collections.Generic.List[object]]::new()
    $current = $null
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($line -eq '[[package]]') {
            $current = [PSCustomObject]@{ name = ''; version = ''; source = '' }
            $packages.Add($current)
        } elseif ($line.StartsWith('[')) {
            $current = $null
        } elseif ($current -and $line -match '^(name|version|source) = "(.*)"$') {
            $current.($Matches[1]) = $Matches[2]
        }
    }
    $packages
}

function Assert-Win7Lockfile([string]$Expected, [string]$Actual) {
    # The win7 build cannot use --locked (its private lockfile records the patched ctor), so the
    # resolved packages are compared with Cargo.lock: only the source of ctor may differ.
    $expectedPackages = @(Get-LockPackages $Expected)
    $actualPackages = @(Get-LockPackages $Actual)
    $versions = { param($list) @($list | ForEach-Object { "$($_.name) $($_.version)" }) }
    $diff = Compare-Object (& $versions $expectedPackages) (& $versions $actualPackages)
    if ($diff) {
        throw "Win7 lockfile packages differ from Cargo.lock: $(($diff | ForEach-Object { "$($_.SideIndicator) $($_.InputObject)" }) -join '; ')"
    }
    $sources = { param($list) @($list | Where-Object { $_.name -ne 'ctor' } | ForEach-Object { "$($_.name) $($_.version) $($_.source)" }) }
    $diff = Compare-Object (& $sources $expectedPackages) (& $sources $actualPackages)
    if ($diff) {
        throw "Win7 lockfile package sources differ from Cargo.lock: $(($diff | ForEach-Object { "$($_.SideIndicator) $($_.InputObject)" }) -join '; ')"
    }
}

function Invoke-CodeSigning([string]$Path) {
    & signtool sign /sha1 $SigningThumbprint /tr $TimestampUrl /td sha256 /fd sha256 $Path
    if ($LASTEXITCODE -ne 0) { throw "Signing failed: $Path" }
    & signtool verify /pa $Path
    if ($LASTEXITCODE -ne 0) { throw "Signature verification failed: $Path" }
}

function Assert-Win7Imports([string]$Path) {
    # Production win7 binaries must not statically import Windows 8+ APIs.
    & node scripts/check-win7-imports.cjs $Path
    if ($LASTEXITCODE -ne 0) { throw "Windows 7 import check failed: $Path" }
}

Push-Location $buildRoot
try {
    & node scripts/check-release-defaults.cjs
    if ($LASTEXITCODE -ne 0) { throw 'Release defaults validation failed' }
    if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS) {
        throw 'Remove RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS overrides to use the supported static CRT configuration'
    }
    # Before the long build: a wrong runtime must not be found out at the end.
    if ($WebView2Runtime) { & (Join-Path $PSScriptRoot 'embed-webview2-runtime.ps1') -Target $Target -Runtime $WebView2Runtime -ValidateOnly }
    if ($isWin7) {
        $components = & rustup component list --installed --toolchain $win7Toolchain
        if ($LASTEXITCODE -ne 0) {
            throw "Toolchain $win7Toolchain is not installed: rustup toolchain install $win7Toolchain --profile minimal --component rust-src"
        }
        if (-not (@($components) -match '^rust-src')) {
            throw "rust-src is not installed for $win7Toolchain (needed by -Z build-std): rustup component add rust-src --toolchain $win7Toolchain"
        }
        # ctor 0.8 (via tauri-utils) only knows the "pc" vendor; patch it for "win7" in a private
        # copy with its own lockfile so the regular Cargo.lock stays untouched.
        $win7Root = Join-Path $artifactRoot 'win7'
        $ctorPatch = Join-Path $win7Root 'patches/ctor'
        $win7Lock = Join-Path $win7Root 'Cargo.lock'
        $meta = & cargo metadata --format-version 1 --locked | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
        $ctor = $meta.packages | Where-Object { $_.name -eq 'ctor' -and $_.source -like 'registry+*' }
        if (@($ctor).Count -ne 1) { throw 'Expected exactly one registry ctor package' }
        # A leftover patch directory would make Copy-Item nest the new copy inside it.
        if (Test-Path -LiteralPath $ctorPatch) { Remove-Item -LiteralPath $ctorPatch -Recurse -Force -ErrorAction Stop }
        if (Test-Path -LiteralPath $ctorPatch) { throw "Could not remove the old ctor patch: $ctorPatch" }
        New-Item -ItemType Directory -Force (Split-Path $ctorPatch) | Out-Null
        Copy-Item -Recurse -LiteralPath (Split-Path $ctor.manifest_path) -Destination $ctorPatch -ErrorAction Stop
        $macros = Join-Path $ctorPatch 'src/macros/mod.rs'
        if (-not (Test-Path -LiteralPath $macros)) { throw 'ctor layout changed; review the Win7 patch' }
        $text = [IO.File]::ReadAllText($macros)
        if (-not $text.Contains('target_vendor = "pc"')) { throw 'ctor layout changed; review the Win7 patch' }
        [IO.File]::WriteAllText($macros, $text.Replace('target_vendor = "pc"', 'target_os = "windows"'))
        Copy-Item -Force -LiteralPath Cargo.lock -Destination $win7Lock -ErrorAction Stop
        $cargoPrefix = @("+$win7Toolchain")
        # No --locked here: see Assert-Win7Lockfile after the build.
        $cargoArgs = @('-Z', 'build-std=std,panic_unwind',
            '--config', "resolver.lockfile-path='$($win7Lock.Replace('\', '/'))'",
            '--config', "patch.crates-io.ctor.path='$($ctorPatch.Replace('\', '/'))'")
    }
    Remove-Item Env:EASYBUSYCHAT_SKIP_UI_BUILD -ErrorAction SilentlyContinue
    & cargo @cargoPrefix build @cargoArgs --release --package easy_busy_chat_ui --bin EasyBusyUI --target $Target --target-dir $uiTargetRoot
    if ($LASTEXITCODE -ne 0) { throw 'UI build failed' }
    $uiArtifact = Join-Path $uiTargetRoot "$Target/release/EasyBusyUI.exe"
    if ($isWin7) { Assert-Win7Imports $uiArtifact }
    if ($SigningThumbprint) { Invoke-CodeSigning $uiArtifact }
    $uiHash = (Get-FileHash -LiteralPath $uiArtifact -Algorithm SHA256).Hash
    $env:EASYBUSYCHAT_UI_EXE = $uiArtifact
    & cargo @cargoPrefix build @cargoArgs --release --package easy_busy_chat_addin --target $Target --target-dir $artifactRoot
    if ($LASTEXITCODE -ne 0) { throw 'DLL build failed' }
    if ((Get-FileHash -LiteralPath $uiArtifact -Algorithm SHA256).Hash -ne $uiHash) { throw 'UI changed during embedding' }
    $dllArtifact = Join-Path $artifactRoot "$Target/release/EasyBusyChat.dll"
    if ($isWin7) {
        Assert-Win7Imports $dllArtifact
        Assert-Win7Lockfile (Join-Path $buildRoot 'Cargo.lock') $win7Lock
    }
    $result = [ordered]@{ DLL = $dllArtifact; EmbeddedUI = $uiArtifact; UISha256 = $uiHash }
    if ($WebView2Runtime) {
        # The same code with the runtime appended; made before signing, which must cover it.
        $webViewDll = Join-Path $artifactRoot "$Target/release/EasyBusyChat-WebView2.dll"
        $embedded = & (Join-Path $PSScriptRoot 'embed-webview2-runtime.ps1') -Dll $dllArtifact -Target $Target -Runtime $WebView2Runtime -Output $webViewDll
        if ($SigningThumbprint) { Invoke-CodeSigning $webViewDll }
        $result.WebView2Dll = $webViewDll
        $result.WebView2Version = $embedded.Runtime
        $result.WebView2DllBytes = (Get-Item -LiteralPath $webViewDll).Length
    }
    if ($SigningThumbprint) { Invoke-CodeSigning $dllArtifact }
    [PSCustomObject]$result
} finally {
    $env:EASYBUSYCHAT_UI_EXE = $previousExe
    $env:EASYBUSYCHAT_SKIP_UI_BUILD = $previousSkip
    Pop-Location
}
