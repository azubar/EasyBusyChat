# Appends a WebView2 Fixed Version runtime to a copy of a Windows 7 DLL, so the component works
# without an installed WebView2. The DLL unpacks it on the first start (addin/src/extractor/).
#
#   ./scripts/embed-webview2-runtime.ps1 -Dll <EasyBusyChat.dll> -Target <win7 target> -Runtime <runtime> -Output <DLL>
#   ./scripts/embed-webview2-runtime.ps1 -Target <win7 target> -Runtime <runtime> -ValidateOnly
#   ./scripts/embed-webview2-runtime.ps1 -SelfTest -Dll <any unsigned DLL> -Output <DLL>   (synthetic runtime)
#
# <runtime>: a folder that contains msedgewebview2.exe, a Fixed Version .cab, or the standalone
# installer .exe of the Microsoft Update Catalog (needs Python 3.11+ and the tar.exe of Windows).
# The DLL must not be signed yet: a signature has to cover the appended data.
param(
    [string]$Dll,
    [ValidateSet('x86_64-win7-windows-msvc', 'i686-win7-windows-msvc')]
    [string]$Target = 'x86_64-win7-windows-msvc',
    [string]$Runtime,
    [string]$Output,
    [string]$WorkDirectory = (Join-Path ([IO.Path]::GetTempPath()) "ebc-webview2-$PID"),
    [switch]$ValidateOnly,
    [switch]$SelfTest
)
$ErrorActionPreference = 'Stop'
# WebView2 109 is the last version that starts on Windows 7 / Server 2008 R2.
$runtimeMajor = 109
$isX64 = $Target.StartsWith('x86_64-')
$machine = if ($isX64) { 0x8664 } else { 0x014c }
$manifestArch = if ($isX64) { 'x86_64' } else { 'x86' }

function Get-PeLayout([string]$Path) {
    # Machine and the end of the last section, where an overlay starts.
    $stream = [IO.File]::OpenRead($Path)
    try {
        $header = [byte[]]::new(4096)
        $length = $stream.Read($header, 0, $header.Length)
        $pe = if ($length -ge 64) { [BitConverter]::ToInt32($header, 60) } else { -1 }
        if ($length -lt 64 -or $header[0] -ne 0x4D -or $header[1] -ne 0x5A -or $pe -lt 0 -or $pe -gt $length - 24 -or
            [BitConverter]::ToUInt32($header, $pe) -ne 0x4550) { throw "Not a PE image: $Path" }
        $table = $pe + 24 + [BitConverter]::ToUInt16($header, $pe + 20)
        $end = 0L
        for ($i = 0; $i -lt [BitConverter]::ToUInt16($header, $pe + 6); $i++) {
            $section = $table + 40 * $i
            if ($section + 40 -gt $length) { throw "Unsupported PE header: $Path" }
            $size = [long][BitConverter]::ToUInt32($header, $section + 16)
            if ($size) { $end = [Math]::Max($end, $size + [BitConverter]::ToUInt32($header, $section + 20)) }
        }
        [PSCustomObject]@{ Machine = [BitConverter]::ToUInt16($header, $pe + 4); End = $end; Length = $stream.Length }
    } finally { $stream.Dispose() }
}

function Expand-Runtime([string]$Path, [string]$Destination) {
    # Returns the folder of msedgewebview2.exe.
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        switch ([IO.Path]::GetExtension($Path)) {
            '.cab' {
                New-Item -ItemType Directory -Force $Destination | Out-Null
                & "$env:SystemRoot\System32\expand.exe" $Path '-F:*' $Destination | Out-Null
                if ($LASTEXITCODE -ne 0) { throw "expand failed: $Path" }
            }
            '.exe' {
                if ((Get-AuthenticodeSignature -LiteralPath $Path).Status -ne 'Valid') { throw "The installer has no valid signature: $Path" }
                & python -I (Join-Path $PSScriptRoot 'unpack-webview2-installer.py') $Path $Destination | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "Cannot unpack the installer: $Path" }
            }
            default { throw "-Runtime must be a folder, a .cab or an .exe installer: $Path" }
        }
        $Path = $Destination
    } elseif (-not (Test-Path -LiteralPath $Path)) { throw "WebView2 runtime not found: $Path" }
    $browsers = @(Get-ChildItem -LiteralPath $Path -Recurse -File -Filter 'msedgewebview2.exe')
    if ($browsers.Count -ne 1) { throw "Expected one msedgewebview2.exe in the runtime, found $($browsers.Count): $Path" }
    $browsers[0].DirectoryName
}

function Assert-Runtime([string]$Folder) {
    $client = 'EBWebView\{0}\EmbeddedBrowserWebView.dll' -f $(if ($isX64) { 'x64' } else { 'x86' })
    $names = 'msedgewebview2.exe', 'msedge.dll', $client
    foreach ($name in $names) {
        if (-not (Test-Path -LiteralPath (Join-Path $Folder $name))) { throw "The WebView2 runtime is incomplete: $name is missing" }
    }
    foreach ($name in $names) {
        $path = Join-Path $Folder $name
        if ((Get-PeLayout $path).Machine -ne $machine) { throw "WebView2 runtime architecture does not match ${Target}: $name" }
        $signature = Get-AuthenticodeSignature -LiteralPath $path
        if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch '(^|, )O=Microsoft Corporation(,|$)') {
            throw "No valid Microsoft signature ($($signature.Status)): $name"
        }
        $version = (Get-Item -LiteralPath $path).VersionInfo.FileVersion
        if ($version -notmatch "^$runtimeMajor\.\d+\.\d+\.\d+$") { throw "WebView2 $runtimeMajor is required for Windows 7, found ${version}: $name" }
    }
    (Get-Item -LiteralPath (Join-Path $Folder 'msedgewebview2.exe')).VersionInfo.FileVersion
}

function New-RuntimeCabinet([string]$Folder, [string]$Cabinet) {
    # One LZX cabinet made by the makecab of Windows; FDI unpacks it on Windows 7 as well.
    $root = (Get-Item -LiteralPath $Folder).FullName.TrimEnd('\')
    $files = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force | Sort-Object FullName)
    $ddf = [Collections.Generic.List[string]]::new()
    $ddf.AddRange([string[]]@('.OPTION EXPLICIT', '.Set Cabinet=ON', '.Set Compress=ON', '.Set CompressionType=LZX',
        '.Set CompressionMemory=21', '.Set MaxDiskSize=0', '.Set FolderSizeThreshold=0', '.Set UniqueFiles=OFF',
        '.Set DiskDirectoryTemplate=', '.Set RptFileName=nul', '.Set InfFileName=nul',
        ".Set CabinetNameTemplate=`"$Cabinet`""))
    foreach ($file in $files) {
        $name = $file.FullName.Substring($root.Length + 1)
        if ($name -match '[^\x20-\x7E]') { throw "Unexpected file name in the runtime: $name" }
        $ddf.Add("`"$($file.FullName)`" `"$name`"")
    }
    $script = "$Cabinet.ddf"
    [IO.File]::WriteAllLines($script, $ddf, [Text.Encoding]::Default)
    & "$env:SystemRoot\System32\makecab.exe" /V0 /F $script | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'makecab failed' }
    [PSCustomObject]@{ Files = $files.Count; Bytes = [long]($files | Measure-Object Length -Sum).Sum }
}

function Add-RuntimeOverlay([string]$Source, [string]$Cabinet, [string]$Version, $Totals, [string]$Destination) {
    $layout = Get-PeLayout $Source
    if ($layout.Machine -ne $machine) { throw "DLL architecture does not match ${Target}: $Source" }
    if ($layout.End -ne $layout.Length) { throw "The DLL is already signed or has appended data: $Source" }
    $length = (Get-Item -LiteralPath $Cabinet).Length
    if ($length -gt [int]::MaxValue) { throw 'The runtime cabinet is larger than 2 GB' }
    $manifest = [Text.Encoding]::UTF8.GetBytes(([ordered]@{
        version = $Version; arch = $manifestArch; sha256 = (Get-FileHash -LiteralPath $Cabinet -Algorithm SHA256).Hash.ToLowerInvariant()
        folder = ''; files = $Totals.Files; bytes = $Totals.Bytes } | ConvertTo-Json -Compress))
    $temporary = "$Destination.tmp"
    Copy-Item -LiteralPath $Source -Destination $temporary -Force
    $stream = [IO.File]::Open($temporary, 'Append')
    try {
        # Layout: see addin/src/extractor/runtime.rs.
        foreach ($part in [Text.Encoding]::ASCII.GetBytes('EBC-WEBVIEW2-RT1'), [BitConverter]::GetBytes([uint32]$manifest.Length),
            [byte[]]::new(4), [BitConverter]::GetBytes([uint64]$length), $manifest) { $stream.Write($part, 0, $part.Length) }
        $cab = [IO.File]::OpenRead($Cabinet)
        try { $cab.CopyTo($stream) } finally { $cab.Dispose() }
    } finally { $stream.Dispose() }
    Move-Item -LiteralPath $temporary -Destination $Destination -Force
}

if (-not $ValidateOnly -and (-not $Dll -or -not $Output)) { throw '-Dll and -Output are required' }
if (-not $SelfTest -and -not $Runtime) { throw '-Runtime is required' }
if (Test-Path -LiteralPath $WorkDirectory) { throw "The work directory already exists: $WorkDirectory" }
$work = (New-Item -ItemType Directory $WorkDirectory).FullName
try {
    if ($SelfTest) {
        $folder = Join-Path $work 'synthetic'
        New-Item -ItemType Directory (Join-Path $folder 'Trust Protection Lists') | Out-Null
        [IO.File]::WriteAllBytes((Join-Path $folder 'msedgewebview2.exe'), [byte[]](1..255 * 400))
        [IO.File]::WriteAllText((Join-Path $folder 'Trust Protection Lists\list one.txt'), 'synthetic')
        [IO.File]::WriteAllText((Join-Path $folder 'empty.dat'), '')
        $version = "$runtimeMajor.0.0.0"
        $layout = Get-PeLayout $Dll
        $machine = $layout.Machine
        $manifestArch = if ($machine -eq 0x8664) { 'x86_64' } else { 'x86' }
    } else {
        $folder = Expand-Runtime (Resolve-Path -LiteralPath $Runtime -ErrorAction Stop).Path (Join-Path $work 'runtime')
        $version = Assert-Runtime $folder
        Write-Host "WebView2 runtime $version for $Target is valid: $folder"
    }
    if ($ValidateOnly) { return }
    $cabinet = Join-Path $work 'runtime.cab'
    $totals = New-RuntimeCabinet $folder $cabinet
    $destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
    Add-RuntimeOverlay (Resolve-Path -LiteralPath $Dll).Path $cabinet $version $totals $destination
    [PSCustomObject]@{ DLL = $destination; Runtime = $version; Files = $totals.Files; UnpackedBytes = $totals.Bytes
        CabinetBytes = (Get-Item -LiteralPath $cabinet).Length; DllBytes = (Get-Item -LiteralPath $destination).Length }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
