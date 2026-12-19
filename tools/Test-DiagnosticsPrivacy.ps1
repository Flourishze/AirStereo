# Run in a fresh pwsh process, passing the built AirStereo2.Core.dll as -CoreDll.
param([Parameter(Mandatory)][string]$CoreDll)
$ErrorActionPreference = 'Stop'
$dll = (Resolve-Path -LiteralPath $CoreDll).Path
$root = (New-Item -ItemType Directory -Force -Path "$PSScriptRoot/../source/Shell/obj/privacy-tests").FullName
# Isolate both portable Data and the settings loader from any real installation.
[AppContext]::SetData('APP_CONTEXT_BASE_DIRECTORY', $root + '\')
$asm = [Reflection.Assembly]::LoadFrom($dll)
$service = [AirStereo2.Services.ReleaseDiagnosticsService]::new()
$log = $service.BackendLogPath
if ($log -ne "$root\Data\service.log") { throw 'Test Data directory is not isolated' }

function Assert-Contains([string]$text, [string]$expected) {
    if (!$text.Contains($expected)) { throw "Missing diagnostic: $expected" }
}
function Assert-Private([string]$text) {
    if ($text -match 'Hidden|192\.0\.2\.|fe80|AABB|AA:BB|AA-BB|D3E4|ff00|12345678|007731|\\032|abcdef99|privacy-tests') {
        throw 'A private fixture value survived redaction'
    }
}

$sample = @'
Device: Hidden Room | Model=AudioAccessory5,1 | IP=192.0.2.1,192.0.2.2 | AirPlay2=True | RAOP=True
Backend build: 1.1.3.0 (git open-rust, mit)
Windows version: Microsoft Windows NT 10.0.26300.0
App base directory: D:\Hidden Folder\App\
File 'C:\Users\Hidden Person\Data\service.log' failed
File 'C:\Users\O'Hidden\Data\service.log' failed
AABBCCD3E4FF@Hidden\032Room._raop._tcp.local: am=AudioAccessory5,1; ipv4-count=1
Hidden\032Room._airplay._tcp.local: deviceid=AA:BB:CC:D3:E4:FF; gid=12345678-1111-1111-1111-111111111111+0+12345678-2222-2222-2222-222222222222; igl=1; gpn=Hidden Room; tsid=12345678111111111111111111111111
Hidden Room: service=AirPlay; ip=192.0.2.1; port=7000; leader=True; tsid=12345678-1111-1111-1111-111111111111; gpn=Hidden Room; airplay2=True
Hidden Room: airplay-record=True; raop-record=True; evidence-source=Hidden\032Room._airplay._tcp.local; grouped=True
MAC:AA:BB:CC:D3:E4:FF AA-BB-CC-D3-E4-FF AABB.CCD3.E4FF
GET /info 192.0.2.1:7000 -> 200 (pw=true, pin=false, key=AA:BB:CC:D3:E4:FF)
{"grandmaster":"abcdef990000ff00","artist":"Hidden Singer","title":"Hidden Track","artwork_base64":"Hidden Artwork"}
GM=abcdef990000ff00
2026-12-19T06:55:31.678582Z  WARN airplay_client::connection: [fe80::ff00%12]:7000 fe80:0:0:0:0:0:0:ff00 ::ffff:192.0.2.1
2026-12-19 14:55:31.678582 +08:00 WARN TCP connect to 192.0.2.2:7000 timed out
RTT=1845ms rtx_req=264 codec=ALAC sr=44100 same_subnet=true vpn=false
Automatic recovery Network: 2 target(s), attempt 5/5
Command: PASSWORD 192.0.2.2 Hidden Password
Command: PIN 007731
Command: NOW_PLAYING Hidden Title
Command: SET_CAPTURE DEVICE Hidden Capture
authorization: Bearer HiddenToken
username=Hidden User; computer=Hidden PC; ssid=Hidden WiFi; PIN=007731; password="Hidden; pass"; private_key=HiddenKey
wifi_name=Hidden WiFi; computerName=Hidden PC; pairing code=HiddenCode; port=7000
device=Hidden Room, serial_number=HiddenSerial, DeviceID=HiddenID
device=192.0.2.1,192.0.2.2 profile=GroupHomePod codec=ALAC sr=44100
cover=data:image/jpeg;base64,HiddenImage==
cover_url=https://Hidden.example/HiddenAlbum
'@
$redacted = $service.GetType()::RedactForUpload($sample)
Assert-Private $redacted
foreach ($fragment in @(
    'Device: Device-01 | Model=AudioAccessory5,1 | IP=Device-IP-01,Device-IP-02',
    'Backend build: 1.1.3.0', 'Windows NT 10.0.26300.0', 'App base directory: <AppDir>',
    'MAC-01@Device-01._raop._tcp.local', 'Device-01._airplay._tcp.local: deviceid=MAC-01',
    'gid=UUID-01+0+UUID-02; igl=1; gpn=Device-01; tsid=UUID-01',
    'Device-01: service=AirPlay; ip=Device-IP-01; port=7000; leader=True; tsid=UUID-01',
    'evidence-source=Device-01; grouped=True', 'MAC:MAC-01 MAC-01 MAC-01',
    'pw=true, pin=false, key=MAC-01)', '"grandmaster":"Clock-01"', 'GM=Clock-01',
    '2026-12-19T06:55:31.678582Z', '[Device-IP-03]:7000 Device-IP-03 Device-IP-01',
    '14:55:31.678582 +08:00 WARN TCP connect to Device-IP-02:7000 timed out',
    'RTT=1845ms rtx_req=264 codec=ALAC sr=44100 same_subnet=true vpn=false', 'attempt 5/5',
    'device=Device-IP-01,Device-IP-02 profile=GroupHomePod codec=ALAC sr=44100', 'pairing code=<redacted>; port=7000'
)) { Assert-Contains $redacted $fragment }
Assert-Contains ($service.GetType()::RedactForUpload('192.0.2.2:7000')) 'Device-IP-01:7000'

$license = [AirStereo2.Services.StoreLicenseSnapshot]::new($false,$true,$false,$null,'test',$null,'Development')
$summary = '{"connected_devices":["192.0.2.1","192.0.2.2"],"artist":"Hidden Artist"}'
[IO.File]::WriteAllText("$log.1", "2026-12-18T06:55:31.678582Z WARN password=HiddenSecret; ip=192.0.2.1`n")
[IO.File]::WriteAllText($log, "2026-12-19T06:55:31.678582Z WARN TCP connect to 192.0.2.2:7000 timed out; SSID=HiddenWiFi`n")
$path = $service.WriteReport($license, "$root\export.txt", $summary)
foreach ($report in [IO.File]::ReadAllText($path), $service.BuildUploadReport($license, $summary)) {
    Assert-Private $report
    Assert-Contains $report '"connected_devices":["Device-IP-01","Device-IP-02"]'
    Assert-Contains $report 'ip=Device-IP-01'
    Assert-Contains $report 'Device-IP-02:7000 timed out'
}

$flags = [Reflection.BindingFlags]'NonPublic,Static'
$collect = $asm.GetType('AirStereo2.Services.DiagnosticsLog').GetMethod('Collect', $flags)
$format = $asm.GetType('AirStereo2.CoreEngineHost').GetMethod('SanitizeDiagnosticsReport', $flags)
foreach ($english in $true, $false) {
    $logs = $collect.Invoke($null, @($log,$english,[DateOnly]::new(2026,12,19)))
    $header = [Collections.Generic.List[string]]::new()
    $header.Add(($sample -split '\r?\n')[0])
    $report = $format.Invoke($null, @($header,$logs,$english))
    Assert-Private $report
    Assert-Contains $report 'Device-IP-02:7000 timed out'
    Assert-Contains $report ($english ? '06:55:31.678582Z' : '14:55:31.678582 +08:00')
    if ($report.Contains('2026-12-18')) { throw 'Previous day leaked into selected date' }
}
Assert-Contains ([IO.File]::ReadAllText($log)) 'HiddenWiFi'
Assert-Contains ([IO.File]::ReadAllText("$log.1")) 'HiddenSecret'
'PASS: diagnostics privacy, discovery correlation, timestamps, daily export, file and upload report, original logs'
