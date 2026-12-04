#Requires -Version 7.0
[CmdletBinding()]
param(
    [string]$IdentityFile = '',
    [string]$Version = '1.1.3',
    [string]$PackageVersion = '',
    [string]$SourceDirectory = '',
    [string]$OutputDirectory = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($IdentityFile)) { $IdentityFile = Join-Path $PSScriptRoot 'store-identity.json' }
if ([string]::IsNullOrWhiteSpace($PackageVersion)) { $PackageVersion = $Version }
if ([string]::IsNullOrWhiteSpace($SourceDirectory)) { $SourceDirectory = Join-Path $root 'dist\release-1.1.3-pure' }
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) { $OutputDirectory = Join-Path $root 'dist' }

foreach ($vCheck in @($Version, $PackageVersion)) {
    if ($vCheck -notmatch '^[1-9]\d*\.\d+\.\d+$' -or @($vCheck.Split('.') | Where-Object { [int]$_ -gt 65535 }).Count) {
        throw "Invalid Store version (must be Major.Minor.Build with 4th revision=0): $vCheck"
    }
}

$identity = Get-Content -LiteralPath $IdentityFile -Raw | ConvertFrom-Json
foreach ($name in @('Name','Publisher','PublisherDisplayName','DisplayName')) {
    if ([string]::IsNullOrWhiteSpace($identity.$name) -or $identity.$name -match 'REPLACE|YOUR_|LocalValidation') {
        throw "Invalid identity field: $name"
    }
}

# Validate application binary versions before packaging (pure 2-process layout)
$engineRel = 'AirStereo2.Engine.exe'
foreach ($bin in @('AirStereo2.exe','AirStereo2.dll','AirStereo2.Core.dll',$engineRel)) {
    $binPath = Join-Path $SourceDirectory $bin
    if (-not (Test-Path -LiteralPath $binPath -PathType Leaf)) { throw "Missing required binary: $bin" }
    $vi = [Diagnostics.FileVersionInfo]::GetVersionInfo($binPath)
    $prodCore = ($vi.ProductVersion -split '\+')[0]
    if ($vi.FileVersion -ne "$Version.0" -or $prodCore -ne $Version) {
        throw "Version mismatch in ${bin}: FileVersion=$($vi.FileVersion) ProductVersion=$($vi.ProductVersion)"
    }
}

$sdk = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin\*\x64\makeappx.exe' |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
$cl = Get-ChildItem 'C:\Program Files*\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\Hostx64\x64\cl.exe' |
    Sort-Object { [version]$_.Directory.Parent.Parent.Parent.Name } -Descending | Select-Object -First 1
if (-not $sdk -or -not $cl) { throw 'Windows SDK (makeappx/makepri) and Visual C++ Build Tools (cl/link) are required.' }

$sdkVersion = $sdk.Directory.Parent.Name
$sdkRoot = 'C:\Program Files (x86)\Windows Kits\10'
$include = Join-Path $sdkRoot "Include\$sdkVersion"
$lib = Join-Path $sdkRoot "Lib\$sdkVersion"
$vc = $cl.Directory.Parent.Parent.Parent.FullName
$makePri = Join-Path $sdk.Directory.FullName 'makepri.exe'

$workRoot = Join-Path $OutputDirectory 'msix-work'
Remove-Item -LiteralPath $workRoot -Recurse -Force -ErrorAction SilentlyContinue
$build = Join-Path $workRoot 'build'
$payload = Join-Path $workRoot 'payload'
$unpack = Join-Path $workRoot 'verified-unpack'
New-Item -ItemType Directory -Force -Path $OutputDirectory, $build, $payload | Out-Null

# Stage clean payload with strict private/build file exclusions
$privateFilePattern = '\.(pfx|pem|key|cer|pdb|log)$|(^|\\)(Diagnostics|obj|bin)(\\|$)|(^|\\)(settings|startup-error|startup-trace|winui-startup|memory-test-trace)'
foreach ($file in Get-ChildItem -LiteralPath $SourceDirectory -File -Recurse) {
    $relative = [IO.Path]::GetRelativePath($SourceDirectory, $file.FullName)
    # Exclude runtime/user data directories, test audio, and non-Store QR donation image
    if ($relative -match '^(Data|engine\\Data|engine\\Assets\\Testing)(\\|$)') { continue }
    if ($file.Name -in @('BuildInfo.json','AirStereo-License.rtf','Uninstall.exe','onboarding_test_audio.mp3','SupportTeaQr.png')) { continue }
    if ($relative -match $privateFilePattern) {
        throw "Unexpected private/build file in payload source: $relative"
    }
    $dest = Join-Path $payload $relative
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    Copy-Item -LiteralPath $file.FullName -Destination $dest
}

# Verify self-contained runtime (required by AirStereo MSIX pipeline)
$config = Get-Content -LiteralPath (Join-Path $payload 'AirStereo2.runtimeconfig.json') -Raw | ConvertFrom-Json
$core = $config.runtimeOptions.includedFrameworks | Where-Object name -eq 'Microsoft.NETCore.App'
if (-not $core) { throw 'A self-contained .NET runtime is required.' }

# Compile WACK-compliant native StartupTask launcher (AirStereoStartup.exe)
$oldInclude = $env:INCLUDE
$oldLib = $env:LIB
try {
    $env:INCLUDE = @("$vc\include","$include\ucrt","$include\shared","$include\um") -join ';'
    $env:LIB = @("$vc\lib\x64","$lib\um\x64","$lib\ucrt\x64") -join ';'
    & $cl.FullName /nologo /c /O2 /MT /guard:cf /W3 /utf-8 "/Fo$build\AirStereoStartup.obj" (Join-Path $PSScriptRoot 'AirStereo2Startup.c')
    if ($LASTEXITCODE -ne 0) { throw 'AirStereoStartup compilation failed.' }
    & "$($cl.Directory.FullName)\link.exe" /nologo /SUBSYSTEM:WINDOWS /MACHINE:X64 /DYNAMICBASE /NXCOMPAT /HIGHENTROPYVA /guard:cf "/OUT:$payload\AirStereoStartup.exe" "$build\AirStereoStartup.obj" kernel32.lib user32.lib
    if ($LASTEXITCODE -ne 0) { throw 'AirStereoStartup linking failed.' }
} finally {
    $env:INCLUDE = $oldInclude
    $env:LIB = $oldLib
}

# Extract highest-resolution 256x256 PNG frame from AirStereo2.ico for crisp Store artwork
$icoPath = Join-Path $root 'source\Shell\AirStereo2.ico'
$icoBytes = [IO.File]::ReadAllBytes($icoPath)
$count = [BitConverter]::ToUInt16($icoBytes, 4)
$bestSize = 0
$bestPng = $null
for ($i = 0; $i -lt $count; $i++) {
    $entryOff = 6 + $i * 16
    $w = $icoBytes[$entryOff]
    if ($w -eq 0) { $w = 256 }
    $bytesInRes = [BitConverter]::ToInt32($icoBytes, $entryOff + 8)
    $imgOff = [BitConverter]::ToInt32($icoBytes, $entryOff + 12)
    $isPng = ($bytesInRes -gt 8 -and $icoBytes[$imgOff] -eq 0x89 -and $icoBytes[$imgOff + 1] -eq 0x50 -and $icoBytes[$imgOff + 2] -eq 0x4E -and $icoBytes[$imgOff + 3] -eq 0x47)
    if ($isPng -and $w -ge $bestSize) {
        $bestSize = $w
        $bestPng = New-Object byte[] $bytesInRes
        [Array]::Copy($icoBytes, $imgOff, $bestPng, 0, $bytesInRes)
    }
}
if (-not $bestPng) { throw "No embedded PNG frame found in $icoPath" }
$masterIconPng = Join-Path $build 'master-icon.png'
[IO.File]::WriteAllBytes($masterIconPng, $bestPng)

Add-Type -AssemblyName System.Drawing
$assets = Join-Path $payload 'Assets'
New-Item -ItemType Directory -Force -Path $assets | Out-Null
function SaveLogo([int]$size, [string]$name) {
    $image = [Drawing.Image]::FromFile($masterIconPng)
    $bitmap = [Drawing.Bitmap]::new($size, $size)
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.Clear([Drawing.Color]::Transparent)
        $graphics.InterpolationMode = [Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $graphics.SmoothingMode = [Drawing.Drawing2D.SmoothingMode]::HighQuality
        $graphics.PixelOffsetMode = [Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $graphics.DrawImage($image, 0, 0, $size, $size)
        $bitmap.Save((Join-Path $assets $name), [Drawing.Imaging.ImageFormat]::Png)
    } finally {
        $graphics.Dispose()
        $bitmap.Dispose()
        $image.Dispose()
    }
}
SaveLogo 50 'StoreLogo.png'
foreach ($scale in @(100,125,150,200,400)) {
    SaveLogo ([int](44 * $scale / 100)) "Square44x44Logo.scale-$scale.png"
    SaveLogo ([int](150 * $scale / 100)) "Square150x150Logo.scale-$scale.png"
}

function XmlEscape([string]$value) { [Security.SecurityElement]::Escape($value) }
@"
<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
 xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
 xmlns:desktop="http://schemas.microsoft.com/appx/manifest/desktop/windows10"
 xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
 IgnorableNamespaces="uap desktop rescap">
 <Identity Name="$(XmlEscape $identity.Name)" Publisher="$(XmlEscape $identity.Publisher)" Version="$PackageVersion.0" ProcessorArchitecture="x64"/>
 <Properties><DisplayName>$(XmlEscape $identity.DisplayName)</DisplayName><PublisherDisplayName>$(XmlEscape $identity.PublisherDisplayName)</PublisherDisplayName><Logo>Assets\StoreLogo.png</Logo></Properties>
 <Dependencies><TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19045.0" MaxVersionTested="$sdkVersion"/></Dependencies>
 <Resources><Resource Language="zh-CN"/><Resource Language="en-US"/></Resources>
 <Applications><Application Id="AirStereo" Executable="AirStereo2.exe" EntryPoint="Windows.FullTrustApplication">
  <uap:VisualElements DisplayName="$(XmlEscape $identity.DisplayName)" Description="AirStereo2 AirPlay audio sender" BackgroundColor="transparent" Square44x44Logo="Assets\Square44x44Logo.png" Square150x150Logo="Assets\Square150x150Logo.png"/>
  <Extensions><desktop:Extension Category="windows.startupTask" Executable="AirStereoStartup.exe" EntryPoint="Windows.FullTrustApplication"><desktop:StartupTask TaskId="AirStereoStartup" Enabled="false" DisplayName="$(XmlEscape $identity.DisplayName)"/></desktop:Extension></Extensions>
 </Application></Applications>
 <Capabilities><Capability Name="internetClientServer"/><Capability Name="privateNetworkClientServer"/><rescap:Capability Name="runFullTrust"/></Capabilities>
</Package>
"@ | Set-Content -LiteralPath (Join-Path $payload 'AppxManifest.xml') -Encoding utf8

# Validate every shipped *.pri index: all candidate paths must resolve inside the package.
foreach ($index in Get-ChildItem -LiteralPath $payload -Filter '*.pri' -File) {
    $dump = Join-Path $build ($index.BaseName + '-validated.xml')
    & $makePri dump /if $index.FullName /of $dump /dt detailed *> (Join-Path $build ($index.BaseName + '-dump.log'))
    if ($LASTEXITCODE -ne 0) { throw "Resource index dump failed: $($index.Name)" }
    [xml]$indexXml = Get-Content -LiteralPath $dump -Raw
    foreach ($entry in $indexXml.SelectNodes('//Candidate[@type="Path"]/Value')) {
        $relative = $entry.InnerText
        $target = [IO.Path]::GetFullPath((Join-Path $payload $relative))
        if (-not $target.StartsWith($payload + '\', [StringComparison]::OrdinalIgnoreCase) -or -not (Test-Path -LiteralPath $target -PathType Leaf)) {
            throw "Resource path outside or missing from package: $relative"
        }
    }
}

# Build combined resources.pri (Store artwork + compiled AirStereo2.pri)
$priConfig = Join-Path $build 'priconfig.xml'
& $makePri createconfig /cf $priConfig /dq zh-CN /pv 10.0.0 *> (Join-Path $workRoot 'makepri-config.log')
if ($LASTEXITCODE -ne 0) { throw 'MakePri createconfig failed.' }
[xml]$priXml = Get-Content -LiteralPath $priConfig -Raw
foreach ($node in @($priXml.SelectNodes('//packaging'))) { [void]$node.ParentNode.RemoveChild($node) }
$priXml.Save($priConfig)

$resourceInput = Join-Path $build 'resource-input'
New-Item -ItemType Directory -Force -Path $resourceInput | Out-Null
Copy-Item -LiteralPath $assets -Destination (Join-Path $resourceInput 'Assets') -Recurse
Copy-Item -LiteralPath (Join-Path $payload 'AirStereo2.pri') -Destination $resourceInput
& $makePri new /pr $resourceInput /cf $priConfig /in $identity.Name /of (Join-Path $payload 'resources.pri') *> (Join-Path $workRoot 'makepri-new.log')
if ($LASTEXITCODE -ne 0) { Get-Content (Join-Path $workRoot 'makepri-new.log') -Tail 25; throw 'MakePri indexing failed.' }

$combinedDump = Join-Path $build 'combined-resources.xml'
& $makePri dump /if (Join-Path $payload 'resources.pri') /of $combinedDump /dt detailed *> (Join-Path $build 'combined-resources-dump.log')
if ($LASTEXITCODE -ne 0) { throw 'Combined resource index dump failed.' }
[xml]$combinedXml = Get-Content -LiteralPath $combinedDump -Raw
foreach ($entry in $combinedXml.SelectNodes('//Candidate[@type="Path"]/Value')) {
    $target = [IO.Path]::GetFullPath((Join-Path $payload $entry.InnerText))
    if (-not $target.StartsWith($payload + '\', [StringComparison]::OrdinalIgnoreCase) -or -not (Test-Path -LiteralPath $target -PathType Leaf)) {
        throw "Combined resource path outside or missing: $($entry.InnerText)"
    }
}
foreach ($xbf in @('App.xbf','ShellView.xbf','SettingsView.xbf')) {
    if (-not $combinedXml.SelectSingleNode("//NamedResource[@name='$xbf']/Candidate[@type='EmbeddedData']")) {
        throw "Missing compiled package XAML in resources.pri: $xbf"
    }
}

# Pack MSIX with MakeAppx (full validation, unsigned for Store upload)
$package = Join-Path $OutputDirectory "AirStereo2-$PackageVersion-x64.msix"
Remove-Item -LiteralPath $package -Force -ErrorAction SilentlyContinue
& $sdk.FullName pack /d $payload /p $package /h SHA256 *> (Join-Path $workRoot 'makeappx-pack.log')
if ($LASTEXITCODE -ne 0) {
    Get-Content (Join-Path $workRoot 'makeappx-pack.log') -Tail 30
    throw 'MakeAppx pack failed.'
}

# Unpack and verify 100% file-by-file SHA-256 round-trip checksum
& $sdk.FullName unpack /p $package /d $unpack *> (Join-Path $workRoot 'makeappx-unpack.log')
if ($LASTEXITCODE -ne 0) { throw 'MakeAppx unpack failed.' }
$files = @(Get-ChildItem -LiteralPath $payload -File -Recurse)
foreach ($file in $files) {
    $relative = [IO.Path]::GetRelativePath($payload, $file.FullName)
    $unpackedFile = Join-Path $unpack $relative
    if (-not (Test-Path -LiteralPath $unpackedFile -PathType Leaf)) { throw "Missing file after unpack: $relative" }
    if ((Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $unpackedFile -Algorithm SHA256).Hash) {
        throw "Roundtrip checksum mismatch: $relative"
    }
}

# Post-unpack strict Store verification (exact parity with AirStereo verify-packages.ps1 + extra PE/remnant checks)
[xml]$manifest = Get-Content -LiteralPath (Join-Path $unpack 'AppxManifest.xml') -Raw
$idNode = $manifest.Package.Identity
if ($idNode.Name -ne $identity.Name -or $idNode.Version -ne "$PackageVersion.0" -or $idNode.Publisher -ne $identity.Publisher -or $idNode.ProcessorArchitecture -ne 'x64') {
    throw 'Unpacked AppxManifest identity/version mismatch.'
}
if ($manifest.Package.Properties.DisplayName -ne $identity.DisplayName -or $manifest.Package.Properties.PublisherDisplayName -ne $identity.PublisherDisplayName) {
    throw 'Unpacked AppxManifest Properties mismatch.'
}
if ($manifest.Package.Dependencies.TargetDeviceFamily.MinVersion -ne '10.0.19045.0') {
    throw 'Minimum Windows version mismatch.'
}
if ($manifest.Package.Applications.Application.Executable -ne 'AirStereo2.exe' -or $manifest.Package.Applications.Application.Id -ne 'AirStereo') {
    throw 'MSIX application entry point or Id mismatch.'
}
$caps = @($manifest.SelectNodes('//*[local-name()="Capability"]') | ForEach-Object { [string]$_.Name } | Sort-Object)
if (($caps -join ',') -ne 'internetClientServer,privateNetworkClientServer,runFullTrust') {
    throw "MSIX capabilities mismatch: $($caps -join ',')"
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::OpenRead($package)
try {
    if (@($archive.Entries | Where-Object FullName -eq 'AppxSignature.p7x').Count -gt 0) {
        throw 'Store submission output must be unsigned (AppxSignature.p7x found).'
    }
    $msixEntries = @($archive.Entries | Where-Object { -not $_.FullName.EndsWith('/') } | ForEach-Object { $_.FullName.Replace('/', '\') })
} finally { $archive.Dispose() }

foreach ($entryName in $msixEntries) {
    if ($entryName -match $privateFilePattern) { throw "Unexpected private/build file in MSIX: $entryName" }
    if ($entryName -match 'onboarding_test_audio') { throw "Unexpected test audio asset in MSIX: $entryName" }
    if ($entryName -match 'SupportTeaQr\.png') { throw "Store MSIX must not ship SupportTeaQr.png: $entryName" }
    if ($entryName -match 'AirStereo2\.Bridge|PresentationFramework|PresentationCore|wpfgfx') { throw "Unexpected legacy/WPF file in MSIX: $entryName" }
}

# Verify PE security flags (x64, ASLR DYNAMICBASE, DEP NXCOMPAT) on all shipped executables
$peChecks = @()
foreach ($exeRel in @('AirStereo2.exe','AirStereoStartup.exe',$engineRel)) {
    $bytes = [IO.File]::ReadAllBytes((Join-Path $unpack $exeRel))
    $peOff = [BitConverter]::ToInt32($bytes, 0x3C)
    $machine = [BitConverter]::ToUInt16($bytes, $peOff + 4)
    $optMagic = [BitConverter]::ToUInt16($bytes, $peOff + 24)
    $dllChars = [BitConverter]::ToUInt16($bytes, $peOff + 24 + 70)
    $isX64 = ($machine -eq 0x8664 -and $optMagic -eq 0x20B)
    $aslr = ($dllChars -band 0x0040) -ne 0
    $nx = ($dllChars -band 0x0100) -ne 0
    $cfg = ($dllChars -band 0x4000) -ne 0
    if (-not $isX64 -or -not $aslr -or -not $nx) {
        throw "PE security check failed for ${exeRel}: x64=$isX64 ASLR=$aslr NX=$nx"
    }
    $peChecks += [ordered]@{ File = $exeRel; x64 = $isX64; DynamicBase = $aslr; NxCompat = $nx; GuardCF = $cfg }
}

# Verify no stray x86/ARM native binaries exist (except WindowsAppSDK's official *_ec.dll resource stub)
foreach ($peFile in Get-ChildItem -LiteralPath $unpack -Include *.exe,*.dll -Recurse -File) {
    if ($peFile.Name -like '*_ec.dll') { continue }
    $b = [IO.File]::ReadAllBytes($peFile.FullName)
    if ($b.Length -lt 0x100 -or $b[0] -ne 0x4D -or $b[1] -ne 0x5A) { continue }
    $pe = [BitConverter]::ToInt32($b, 0x3C)
    $m = [BitConverter]::ToUInt16($b, $pe + 4)
    $mag = [BitConverter]::ToUInt16($b, $pe + 24)
    $clrOff = if ($mag -eq 0x20B) { $pe + 24 + 112 + 14 * 8 } else { $pe + 24 + 96 + 14 * 8 }
    $clrRva = [BitConverter]::ToUInt32($b, $clrOff)
    if ($m -ne 0x8664 -and $clrRva -eq 0) {
        throw "Unexpected non-x64 native binary in x64 MSIX: $([IO.Path]::GetRelativePath($unpack, $peFile.FullName))"
    }
}

# Local workspace / profile path leak scan on key binaries and manifest
$forbiddenTokens = @(
    $root.ToLowerInvariant(),
    $env:USERPROFILE.ToLowerInvariant()
) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -Unique
foreach ($scanRel in @('AppxManifest.xml','AirStereo2.exe','AirStereo2.dll','AirStereo2.Core.dll','AirStereoStartup.exe',$engineRel)) {
    $raw = [IO.File]::ReadAllBytes((Join-Path $unpack $scanRel))
    $ascii = [Text.Encoding]::Latin1.GetString($raw).ToLowerInvariant()
    $utf16 = [Text.Encoding]::Unicode.GetString($raw).ToLowerInvariant()
    foreach ($tok in $forbiddenTokens) {
        if ($ascii.Contains($tok) -or $utf16.Contains($tok)) {
            throw "Local path token '$tok' leaked into $scanRel"
        }
    }
}

$hash = (Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  $([IO.Path]::GetFileName($package))" | Set-Content -LiteralPath "$package.sha256" -Encoding ascii

$info = [ordered]@{
    Date = (Get-Date).ToString('o')
    Version = "$PackageVersion.0"
    AppVersion = $Version
    Identity = $identity
    Architecture = 'x64'
    Signed = $false
    MinimumWindowsVersion = '10.0.19045.0'
    WindowsSDK = $sdkVersion
    CoreRuntime = $core.version
    WindowsAppSDK = '1.8.260921001'
    FilesVerified = $files.Count
    MsixEntryCount = $msixEntries.Count
    SHA256 = $hash
    Bytes = (Get-Item -LiteralPath $package).Length
    ResourceIndexGenerated = $true
    EmbeddedXbfVerified = @('App.xbf','ShellView.xbf','SettingsView.xbf')
    PrivateFileCheckPassed = $true
    ZeroRemnantScanPassed = $true
    PeSecurityChecks = $peChecks
}
$info | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $workRoot 'PackageInfo.json') -Encoding utf8
Write-Output "MSIX_OK package=$package bytes=$((Get-Item -LiteralPath $package).Length) filesVerified=$($files.Count) sha256=$hash"
