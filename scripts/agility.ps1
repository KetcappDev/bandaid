# Puts Microsoft's D3D12 Agility SDK runtime, version 1.620.2 (the one larp.exe asks for:
# apps\larp\src\agility.rs), into target\release\D3D12\ beside larp.exe. Without it the D3D12
# loader makes no device and the game stops at its start. Run it once after building; safe to run again.
#
# The files come from the package Microsoft.Direct3D.D3D12 1.620.2 on nuget.org (redistributable),
# build\native\bin\x64: D3D12Core.dll and d3d12SDKLayers.dll. Each is checked against its SHA-256
# below and its Microsoft signature before it is used.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $PSScriptRoot
$version = '1.620.2'
$want = [ordered]@{
    'D3D12Core.dll'      = '70A6D47D335B4A15180544C01A35B84474522A369DC582D85FE057313A3AEAA0'
    'd3d12SDKLayers.dll' = '3140822F550003D322B0A0681E0C40AF7364C561296A1D7EEB96B3258C9CD32D'
}
# Beside larp.exe: bin\D3D12 in a release, target\release\D3D12 in a source tree.
$to = if (Test-Path (Join-Path $PSScriptRoot 'larp.exe')) { Join-Path $PSScriptRoot 'D3D12' } else { Join-Path $here 'target\release\D3D12' }

function Test-Runtime {
    foreach ($name in $want.Keys) {
        $f = Join-Path $to $name
        if (-not (Test-Path $f) -or (Get-FileHash $f -Algorithm SHA256).Hash -ne $want[$name]) { return $false }
    }
    return $true
}

if (Test-Runtime) { Write-Host "D3D12 runtime ${version}: already in $to"; return }

$work = Join-Path ([IO.Path]::GetTempPath()) "larp-agility-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Force $work | Out-Null
try {
    $package = Join-Path $work 'package.zip'
    $url = "https://www.nuget.org/api/v2/package/Microsoft.Direct3D.D3D12/$version"
    Write-Host "D3D12 runtime ${version}: downloading $url"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $package
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($package)
    try {
        foreach ($name in $want.Keys) {
            $entry = $zip.Entries | Where-Object { $_.FullName -eq "build/native/bin/x64/$name" }
            if (-not $entry) { throw "the package has no build/native/bin/x64/$name" }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $work $name), $true)
        }
    } finally { $zip.Dispose() }
    foreach ($name in $want.Keys) {
        $f = Join-Path $work $name
        $hash = (Get-FileHash $f -Algorithm SHA256).Hash
        if ($hash -ne $want[$name]) { throw "${name}: SHA-256 $hash, not the expected $($want[$name])" }
        $sig = Get-AuthenticodeSignature $f
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch '^CN=Microsoft Corporation,') {
            throw "${name}: not signed by Microsoft ($($sig.Status))"
        }
    }
    New-Item -ItemType Directory -Force $to | Out-Null
    foreach ($name in $want.Keys) { Copy-Item -Force (Join-Path $work $name) (Join-Path $to $name) }
    Write-Host "D3D12 runtime ${version}: in $to"
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
