# make-release.ps1: lays out the binary release folder from a build of this tree.
#
#   powershell -ExecutionPolicy Bypass -File scripts\make-release.ps1 -Out <new folder> -Libs <folder>
#
# -Larp      larp.exe (default target\release\larp.exe)
# -Launcher  the launcher (default launcher\target\release\Bandaid.exe; build it with
#            cargo build --release in launcher\)
# -Shaders   a folder of replacement shaders to ship as bin\shader-replace (default: none; the play set runs
#            every shader as translated, LARP_SHADER_REPLACE=0)
# -Libs      a folder holding what is not built here: D3D12\ (scripts\agility.ps1 fetches it), dlss\, fsr\,
#            streamline\ and msvcp140.dll, vcruntime140.dll, vcruntime140_1.dll (an earlier release's bin\ will do)
#
# The folder gets: Bandaid.exe, Play.cmd, Play Series S.cmd, options.ini, bindings.ini, play-set.txt, env.ini, game-dir.txt,
# presets\, README.txt, CHANGES.txt, LICENSE, CREDITS.md, THIRD-PARTY.txt, and bin\ with larp.exe, launch.ps1, agility.ps1, version.json,
# and the libraries; then SHA256SUMS.txt over all of it.
param(
    [Parameter(Mandatory)][string]$Out,
    [Parameter(Mandatory)][string]$Libs,
    [string]$Larp,
    [string]$Launcher,
    [string]$Shaders
)
$ErrorActionPreference = 'Stop'
$src = Split-Path $PSScriptRoot -Parent
if (-not $Larp) { $Larp = Join-Path $src 'target\release\larp.exe' }
if (-not $Launcher) { $Launcher = Join-Path $src 'launcher\target\release\Bandaid.exe' }
foreach ($p in $Larp, $Launcher, $Libs) {
    if (-not (Test-Path $p)) { throw "not found: $p" }
}
if ($Shaders -and -not (Test-Path $Shaders)) { throw "not found: $Shaders" }
if (Test-Path $Out) { throw "$Out is there already: give a new folder" }

$bin = Join-Path $Out 'bin'
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item $Launcher (Join-Path $Out 'Bandaid.exe')
foreach ($f in 'options.ini', 'play-set.txt', 'env.ini', 'game-dir.txt', 'LICENSE', 'CREDITS.md', 'packaging\bindings.ini') {
    Copy-Item (Join-Path $src $f) $Out
}
$rel = Join-Path $src 'packaging\release'
foreach ($f in 'Play.cmd', 'Play Series S.cmd', 'README.txt', 'CHANGES.txt', 'THIRD-PARTY.txt') {
    Copy-Item -LiteralPath (Join-Path $rel $f) $Out
}
New-Item -ItemType Directory -Force (Join-Path $Out 'presets') | Out-Null
Get-ChildItem (Join-Path $src 'presets') -Filter *.ini | Copy-Item -Destination (Join-Path $Out 'presets')

Copy-Item $Larp $bin
Copy-Item (Join-Path $src 'scripts\launch.ps1') $bin
Copy-Item (Join-Path $src 'scripts\agility.ps1') $bin
Copy-Item (Join-Path $rel 'version.json') $bin
foreach ($d in 'D3D12', 'dlss', 'fsr', 'streamline') {
    $from = Join-Path $Libs $d
    if (Test-Path $from) { Copy-Item -Recurse $from $bin } else { Write-Host "no $d in ${Libs}: left out" }
}
foreach ($f in 'msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll') {
    $from = Join-Path $Libs $f
    if (Test-Path $from) { Copy-Item $from $bin } else { Write-Host "no $f in ${Libs}: left out" }
}
if ($Shaders) { Copy-Item -Recurse $Shaders (Join-Path $bin 'shader-replace') }

# Checksums of every file, paths relative to the folder.
$root = (Resolve-Path $Out).Path.TrimEnd('\') + '\'
$lines = Get-ChildItem $Out -Recurse -File | Where-Object { $_.Name -ne 'SHA256SUMS.txt' } | Sort-Object FullName | ForEach-Object {
    $h = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
    "$h *$($_.FullName.Substring($root.Length).Replace('\', '/'))"
}
[IO.File]::WriteAllLines((Join-Path $Out 'SHA256SUMS.txt'), [string[]]$lines)
Write-Host "release laid out in $Out ($($lines.Count) files)"
