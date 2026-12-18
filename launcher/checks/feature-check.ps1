# The launcher's features end to end, on scratch copies only.
#   powershell -NoProfile -ExecutionPolicy Bypass -File checks\feature-check.ps1 -Exe <Bandaid.exe>
#       -Work <empty scratch folder> -Launch <a launch.ps1> -PlaySet <play-set.txt> -Presets <presets folder>
#       -Settings <a settings.ini of the game>
# Builds two copies of a launcher's folder in -Work: the source layout (scripts\launch.ps1, target\release\larp.exe)
# and the release layout (Bandaid.exe at the top, bin\launch.ps1, bin\larp.exe), each with an empty larp.exe and
# D3D12 files, a fake game program, a data folder and a save folder of their own. Runs the launcher's
# --feature-test on each (the release one as Bandaid.exe, without --root, so it finds its folder itself), then runs
# that copy's launch.ps1 -DryRun on every options.ini the launcher kept and checks the switches against
# launch.ps1's own table. -DryRun starts nothing; nothing outside -Work is written. Results: -Work\results.tsv.
param(
    [Parameter(Mandatory)] [string]$Exe,
    [Parameter(Mandatory)] [string]$Work,
    [Parameter(Mandatory)] [string]$Launch,
    [Parameter(Mandatory)] [string]$PlaySet,
    [Parameter(Mandatory)] [string]$Presets,
    [Parameter(Mandatory)] [string]$Settings
)
$ErrorActionPreference = 'Stop'
if (Test-Path $Work) { if (@(Get-ChildItem $Work -Force).Count -gt 0) { throw "$Work is not empty" } }
New-Item -ItemType Directory -Force $Work | Out-Null
$Work = (Resolve-Path $Work).Path
$results = [System.Collections.Generic.List[string]]::new()
$fails = 0
function Result([string]$layout, [string]$feature, [string]$how, [bool]$ok, [string]$detail) {
    $script:results.Add("$layout`t$feature`t$how`t$(if ($ok) { 'ok' } else { 'FAIL' })`t$detail")
    if (-not $ok) { $script:fails++; Write-Host "FAIL $layout $feature : $detail" }
}

# launch.ps1's table of options and switches, read from the script itself.
$text = Get-Content $Launch
$from = ($text | Select-String -SimpleMatch 'function Same(' | Select-Object -First 1).LineNumber
$to = ($text | Select-String -SimpleMatch 'foreach ($k in $extra.Keys) { $opt[$k] = $extra[$k].default }' | Select-Object -First 1).LineNumber
Invoke-Expression (($text[($from - 1)..($to - 2)]) -join "`n")
$playNames = @(Get-Content $PlaySet | ForEach-Object { if ($_ -match '^\s*(LARP_[A-Z0-9_]+)=') { $matches[1] } })
$folderKeys = 'cache_dir', 'data_dir', 'fresh_save', 'dlss_dir', 'fsr_dir', 'streamline_dir'
$folderWords = @{ cache_dir = 'default'; data_dir = 'default'; fresh_save = 'off'; dlss_dir = 'none'; fsr_dir = 'none'; streamline_dir = 'none' }

function Read-Ini([string]$file) {
    $h = @{}
    foreach ($line in Get-Content $file) {
        $t = ($line -replace '[;#].*$', '').Trim().Trim([char]0xFEFF)
        if ($t -match '^([^=]+)=(.*)$') { $h[$matches[1].Trim().ToLowerInvariant()] = $matches[2].Trim().Trim('"') }
    }
    $h
}
# What a base option's value should set (launch.ps1's section 2), as name/value pairs; stream_budget is an argument.
function Base-Expect([string]$k, [string]$v) {
    switch ($k) {
        'frame_rate' { return @('LARP_FRAME_RATE', $v) }
        'warm_up' { if ($v -eq 'all') { return @('LARP_WARM', 'all') } }
        'mfg_unlocker' { if ($v -eq 'on') { return @('LARP_MFG_UNLOCKER', '1') } }
        'display_mode' { if ($v -eq 'borderless') { return @('LARP_DISPLAY_MODE', 'borderless') } }
        'monitor' { if ($v -ne 'main') { return @('LARP_MONITOR', $v) } }
        'ds_triggers' { if ($v -eq 'on') { return @('LARP_DS_TRIGGERS', '1') } elseif ($v -eq 'off') { return @('LARP_DS_TRIGGERS', '0') } }
        'ds_lightbar' { if ($v -ne 'default') { return @('LARP_DS_LIGHTBAR', $v) } }
        'resolution' { if ($v -ne 'default') { return @('LARP_RESOLUTION', $v) } }
    }
    @()
}

function Make-Copy([string]$layout) {
    $base = Join-Path $Work $layout
    $root = Join-Path $base 'root'
    $bin = if ($layout -eq 'release') { Join-Path $root 'bin' } else { Join-Path $root 'target\release' }
    $scripts = if ($layout -eq 'release') { $bin } else { Join-Path $root 'scripts' }
    foreach ($d in $root, $bin, $scripts, (Join-Path $bin 'D3D12'), (Join-Path $root 'logs'), (Join-Path $base 'game'),
        (Join-Path $base 'data\7952987A\saves'), (Join-Path $base 'save-src\7952987A\saves')) { New-Item -ItemType Directory -Force $d | Out-Null }
    if ($layout -eq 'release') { foreach ($d in 'dlss', 'fsr', 'streamline', 'shader-replace') { New-Item -ItemType Directory -Force (Join-Path $bin $d) | Out-Null } }
    Set-Content (Join-Path $root 'FEATURE-TEST-COPY') 'scratch copy for --feature-test'
    Copy-Item $Launch (Join-Path $scripts 'launch.ps1')
    Copy-Item $PlaySet (Join-Path $root 'play-set.txt')
    Copy-Item $Presets (Join-Path $root 'presets') -Recurse
    New-Item -ItemType File (Join-Path $root 'env.ini') | Out-Null
    # Empty stand-ins: -DryRun only checks that they are there.
    foreach ($f in 'larp.exe', 'D3D12\D3D12Core.dll', 'D3D12\d3d12SDKLayers.dll') { New-Item -ItemType File (Join-Path $bin $f) | Out-Null }
    $game = Join-Path $base 'game\title-test.exe'
    New-Item -ItemType File $game | Out-Null
    Set-Content -Encoding utf8 (Join-Path $root 'game-dir.txt') $game
    # options.ini: every option at launch.ps1's default, the folders at their words.
    $lines = @('; feature-test copy', 'frame_rate = 60', 'resolution = default', 'display_mode = window', 'monitor = main', 'priority = high',
        'stream_budget = default', 'warm_up = used', 'mfg_unlocker = off', 'ds_triggers = auto', 'ds_lightbar = default')
    foreach ($k in $extra.Keys) { $lines += "$k = $($extra[$k].default)" }
    foreach ($k in $folderKeys) { $lines += "$k = $($folderWords[$k])" }
    Set-Content -Encoding utf8 (Join-Path $root 'options.ini') $lines
    # The game's data folder (settings.ini, a save played forward) and a save folder to put back from.
    Copy-Item $Settings (Join-Path $base 'data\7952987A\settings.ini')
    Set-Content (Join-Path $base 'data\7952987A\saves\played-forward.txt') 'should go'
    Set-Content (Join-Path $base 'save-src\7952987A\saves\SAVE00000') 'the fixed save'
    Copy-Item $Settings (Join-Path $base 'save-src\7952987A\settings.ini')
    if ($layout -eq 'release') { Copy-Item $Exe (Join-Path $root 'Bandaid.exe') }
    @{ base = $base; root = $root; script = (Join-Path $scripts 'launch.ps1'); exe = (Join-Path $bin 'larp.exe'); game = $game; out = (Join-Path $base 'out') }
}

# launch.ps1 -DryRun on an options.ini: its lines, or the error it stops with.
function Dry($c, [string]$ini, [string[]]$more = @()) {
    Copy-Item $ini (Join-Path $c.root 'options.ini') -Force
    try { $out = @(& $c.script -DryRun @more *>&1 | ForEach-Object { "$_" }); @{ ok = $true; lines = $out } }
    catch { @{ ok = $false; lines = @("$($_.Exception.Message)") } }
}
function Switches($lines) { $h = [ordered]@{}; foreach ($l in $lines) { if ($l -match '^(LARP_[A-Z0-9_]+)=(.*)$') { $h[$matches[1]] = $matches[2] } }; $h }

foreach ($layout in 'source', 'release') {
    $c = Make-Copy $layout
    $argv = if ($layout -eq 'release') { @('--feature-test', $c.out) } else { @('--feature-test', $c.out, '--root', $c.root) }
    $launcher = if ($layout -eq 'release') { Join-Path $c.root 'Bandaid.exe' } else { $Exe }
    $p = Start-Process -FilePath $launcher -ArgumentList $argv -WorkingDirectory $c.base -PassThru -Wait
    Result $layout 'feature run' 'launcher --feature-test' ($p.ExitCode -eq 0) "exit $($p.ExitCode)"
    $manifest = Join-Path $c.out 'manifest.tsv'
    if (-not (Test-Path $manifest)) { Result $layout 'manifest' 'manifest.tsv' $false 'missing'; continue }
    $rows = @(Get-Content $manifest | ForEach-Object { , ($_ -split "`t") })
    $prev = $null
    $pictureKeys = @($rows | Where-Object { $_[1] -eq 'opt' -and $_[2] -eq 'PICTURE' } | ForEach-Object { $_[3] } | Select-Object -Unique)
    $snapBefore = @{}
    foreach ($r in $rows) {
        $n = $r[0]; $what = $r[1]
        $ini = if ($n -ne '-') { Join-Path $c.out "$n.ini" } else { $null }
        $o = if ($ini) { Read-Ini $ini } else { $null }
        switch ($what) {
            'root' {
                $ok = ($r[2] -eq $c.root) -and ($r[4] -eq $(if ($layout -eq 'release') { 'true' } else { 'false' })) -and ($r[6] -eq $c.script) -and ($r[8] -eq $c.exe)
                Result $layout 'folder found' 'manifest root/script/larp.exe' $ok ($r[2..8] -join ' ')
            }
            'opt' {
                $page = $r[2]; $k = $r[3]; $v = $r[4]
                $wrote = $o[$k] -eq $v
                $d = Dry $c $ini
                # The same options.ini with this key at its default: what the value alone adds or takes away.
                $def = if ($extra.Contains($k)) { $extra[$k].default } else { @{ frame_rate = '60'; resolution = 'default'; display_mode = 'window'; monitor = 'main'; priority = 'high'; stream_budget = 'default'; warm_up = 'used'; mfg_unlocker = 'off'; ds_triggers = 'auto'; ds_lightbar = 'default' }[$k] }
                $tmp = Join-Path $c.base 'variant.ini'
                Set-Content $tmp (@(Get-Content $ini) | ForEach-Object { if ($_ -match "^\s*$([regex]::Escape($k))\s*=") { "$k = $def" } else { $_ } })
                $d0 = Dry $c $tmp
                $s = Switches $d.lines; $s0 = Switches $d0.lines
                $expect = if ($extra.Contains($k)) { $set = $extra[$k].sets[$v.ToLowerInvariant()]; if ($set) { @($set) } else { @() } } else { @(Base-Expect $k $v) }
                $names = @(for ($i = 0; $i -lt $expect.Count; $i += 2) { $expect[$i].TrimStart('+') })
                $bad = @()
                for ($i = 0; $i -lt $expect.Count; $i += 2) {
                    $name = $expect[$i].TrimStart('+'); $want = $expect[$i + 1]
                    if ($want -eq '') { if ($s.Contains($name)) { $bad += "$name still set" } }
                    elseif ($expect[$i].StartsWith('+')) { if (-not ("$($s[$name])" -eq $want -or "$($s[$name])".EndsWith(",$want"))) { $bad += "$name=$($s[$name]) (wants ...$want)" } }
                    elseif ($s[$name] -ne $want) { $bad += "$name=$($s[$name]) (wants $want)" }
                }
                $diff = @(@($s.Keys) + @($s0.Keys) | Select-Object -Unique | Where-Object { $s[$_] -ne $s0[$_] })
                # A switch the default value sets (hdr_auto = off: LARP_HDR_AUTO=0) is taken away by a value that sets none.
                $defNames = @(); if ($extra.Contains($k)) { $ds = $extra[$k].sets[$def.ToLowerInvariant()]; if ($ds) { $defNames = @(for ($i = 0; $i -lt $ds.Count; $i += 2) { $ds[$i].TrimStart('+') }) } }
                $extraDiff = @($diff | Where-Object { $_ -notin $names -and -not ($k -eq 'play_set' -and $_ -in $playNames) -and -not ($_ -in $defNames -and -not $s.Contains($_)) })
                if ($extraDiff) { $bad += "also changed: $($extraDiff -join ',')" }
                if ($k -eq 'stream_budget' -and $v -ne 'default' -and -not ($d.lines -match "--stream-budget $v")) { $bad += 'no --stream-budget' }
                $ok = $wrote -and $d.ok -and $d0.ok -and $bad.Count -eq 0
                $shown = if ($expect.Count) { (& { for ($i = 0; $i -lt $expect.Count; $i += 2) { "$($expect[$i])=$($expect[$i + 1])" } }) -join ' ' } elseif ($k -eq 'priority') { '(process priority, set after the start)' } else { '(no switch)' }
                Result $layout "$page $k = $v" 'clicked value, options.ini, -DryRun switches' $ok "$shown$(if (-not $wrote) { "; options.ini has $($o[$k])" })$(if (-not $d.ok) { "; dry run: $($d.lines -join ' ')" })$(if ($bad) { '; ' + ($bad -join '; ') })"
            }
            'reset' {
                $k = $r[3]; $v = $r[4]
                $d = Dry $c $ini
                Result $layout "$($r[2]) $k back to default" 'Reset (right click / undo), options.ini, -DryRun' (($o[$k] -eq $v) -and $d.ok) "options.ini $k = $($o[$k])"
            }
            'toggle' { Result $layout 'PLAY Skip intro switch' 'Step' ($r[4] -eq 'false') "skip_intro now $($r[4])" }
            'toggle-reset' { Result $layout 'PLAY Skip intro back' 'Reset' ($r[4] -eq 'true') "skip_intro now $($r[4])" }
            'folder-browse' {
                $k = $r[2]; $path = $r[3]
                $d = Dry $c $ini; $s = Switches $d.lines
                $sw = @{ cache_dir = @('LARP_CACHE_DIR'); data_dir = @('LARP_DATA_DIR'); dlss_dir = @('LARP_DLSS_PATH'); fsr_dir = @('LARP_FSR_PATH'); streamline_dir = @('LARP_STREAMLINE_DIR', 'LARP_SKODAR_PATH'); fresh_save = @() }[$k]
                if ($k -eq 'fresh_save') {
                    # data_dir is larp's shared one here: launch.ps1 refuses, and the row says so (or that the folder has no saves).
                    $ok = ($o[$k] -eq $path) -and -not $d.ok -and ($r[4] -match 'saves|Data folder')
                    Result $layout "Browse $k" 'picker answer, options.ini, -DryRun refuses' $ok "row: $($r[4]); dry run: $($d.lines -join ' ')"
                } else {
                    $bad = @($sw | Where-Object { $s[$_] -ne $path })
                    Result $layout "Browse $k" 'picker answer, options.ini, -DryRun switch' (($o[$k] -eq $path) -and $d.ok -and -not $bad) "$($sw -join ',') = $path$(if ($bad) { "; got $(($bad | ForEach-Object { "$_=$($s[$_])" }) -join ' ')" })"
                }
            }
            'folder-open' { Result $layout "Open $($r[2])" 'what would open' ($r[3] -like "open *") $r[3] }
            'folder-word' {
                $k = $r[2]; $d = Dry $c $ini; $s = Switches $d.lines
                $sw = @{ cache_dir = 'LARP_CACHE_DIR'; data_dir = 'LARP_DATA_DIR'; dlss_dir = 'LARP_DLSS_PATH'; fsr_dir = 'LARP_FSR_PATH'; streamline_dir = 'LARP_STREAMLINE_DIR'; fresh_save = '' }[$k]
                Result $layout "$k Default/Off segment" 'options.ini word, switch gone' (($o[$k] -eq $r[3]) -and $d.ok -and (-not $sw -or -not $s.Contains($sw))) "options.ini $k = $($o[$k])"
            }
            'folder-again' { Result $layout "$($r[2]) Folder segment" 'remembered folder back' ($o[$r[2]] -eq $r[3]) "options.ini = $($o[$r[2]])" }
            'folder-inside-refused' { Result $layout "$($r[2]) inside the launcher's folder" 'Browse refused' (($o[$r[2]] -eq $r[3]) -and ($r[4] -match 'inside')) $r[4] }
            'folder-reset' { Result $layout "$($r[2]) reset" 'Reset' ($o[$r[2]] -eq $r[3]) "options.ini = $($o[$r[2]])" }
            'folder-relative' {
                $d = Dry $c $ini; $s = Switches $d.lines
                $want = $r[3]
                Result $layout 'relative folder (dlss_dir = rel-dlss)' 'row and launch.ps1 both under the folder' (($r[4] -eq 'fixed=false') -and ($r[5] -eq "path=$want") -and ($s['LARP_DLSS_PATH'] -eq $want)) "$($r[4]) $($r[5]); LARP_DLSS_PATH=$($s['LARP_DLSS_PATH'])"
            }
            'fresh-save-shared' {
                $d = Dry $c $ini
                Result $layout 'Fresh save with the shared data folder' 'row warns, -DryRun refuses' (($r[4] -eq 'fixed=true') -and -not $d.ok -and ($d.lines -join ' ') -match 'data_dir of its own') "row: $($r[5]); dry run: $($d.lines -join ' ')"
            }
            'fresh-save-own' {
                $d = Dry $c $ini
                $saves = Join-Path $c.base 'data\7952987A\saves'
                $put = ($d.lines -join "`n") -match [regex]::Escape("saves: put back from $($r[3])\7952987A\saves")
                $files = @(Get-ChildItem $saves -Name)
                $ok = ($r[4] -eq 'fixed=false') -and $d.ok -and $put -and ($files -contains 'SAVE00000') -and -not ($files -contains 'played-forward.txt')
                Result $layout 'Fresh save with a data folder of its own' '-DryRun puts the saves back' $ok "saves now: $($files -join ', ')"
            }
            'fresh-save-off' { $d = Dry $c $ini; Result $layout 'Fresh save Off' 'options.ini, -DryRun' (($o['fresh_save'] -eq 'off') -and $d.ok -and -not (($d.lines -join ' ') -match 'saves: put back')) "fresh_save = $($o['fresh_save'])" }
            'preset' {
                $name = $r[2]; $file = $r[3]
                $d = Dry $c $ini
                $bad = @()
                $resetAll = $false
                $settingsNow = Join-Path $c.out "$n.settings.ini"
                $game = if (Test-Path $settingsNow) { Read-Ini $settingsNow } else { @{} }
                $before = Read-Ini $Settings
                foreach ($line in Get-Content $file) {
                    $t = ($line -replace '[;#].*$', '').Trim()
                    if ($t -notmatch '^([^=]+)=(.*)$') { continue }
                    $pk = $matches[1].Trim().ToLowerInvariant(); $pv = $matches[2].Trim().Trim('"')
                    if ($pk -eq 'launcher.*') { $resetAll = $pv -eq 'default'; continue }
                    if ($pk -eq 'game.*' -or $pk -eq 'launcher._console') { continue }
                    if ($pk -like 'launcher.*') {
                        $key = $pk.Substring(9)
                        if ($key -eq 'streamline') { $key = 'fg_backend'; $pv = if ($pv -eq 'on') { 'streamline' } else { 'native' } }
                        if ($o.ContainsKey($key) -and $key -notin $folderKeys -and $o[$key] -ne $pv) { $bad += "$key=$($o[$key]) (preset $pv)" }
                    } elseif ($before.ContainsKey($pk) -and $game[$pk] -ne $pv) { $bad += "settings.ini $pk=$($game[$pk]) (preset $pv)" }
                }
                Result $layout "Preset $name" 'Load, options.ini and settings.ini against the file, -DryRun' (($bad.Count -eq 0) -and $d.ok) "$($r[4])$(if ($bad) { '; ' + ($bad -join '; ') })$(if (-not $d.ok) { '; dry run: ' + ($d.lines -join ' ') })"
                $snapBefore['preset'] = $o
            }
            'reset-all-asks' { Result $layout 'Reset all, first click' 'asks, writes nothing' (($null -ne $prev) -and (Compare-Object @($prev.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) @($o.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })) -eq $null) '' }
            'reset-all' {
                $bad = @($o.Keys | Where-Object { $_ -notin $folderKeys } | Where-Object {
                    $def = if ($extra.Contains($_)) { $extra[$_].default } else { @{ frame_rate = '60'; resolution = 'default'; display_mode = 'window'; monitor = 'main'; priority = 'high'; stream_budget = 'default'; warm_up = 'used'; mfg_unlocker = 'off'; ds_triggers = 'auto'; ds_lightbar = 'default' }[$_] }
                    $o[$_] -ne $def })
                $kept = @($folderKeys | Where-Object { $o[$_] -ne $prev[$_] })
                Result $layout 'Reset all, second click' 'every option default, folders kept' (($bad.Count -eq 0) -and ($kept.Count -eq 0)) "not default: $($bad -join ',') folders changed: $($kept -join ',')"
            }
            'slot-saved' { Result $layout 'Slot 1 Save' 'slot file written' (Test-Path (Join-Path $c.out 'slot-1.ini')) '' }
            'slot-loaded' { Result $layout 'Slot 1 Load after Reset all' 'options back' (($o['frame_rate'] -eq '30') -and ($o['upscaler'] -eq 'fsr')) "frame_rate=$($o['frame_rate']) upscaler=$($o['upscaler'])" }
            'reset-page-asks' { Result $layout 'Reset page, first click' 'asks' ($o['vsync'] -eq 'on') "vsync=$($o['vsync'])" }
            'reset-page' {
                if ($r[2] -eq 'PICTURE') {
                    $bad = @($pictureKeys | Where-Object { $def = if ($extra.Contains($_)) { $extra[$_].default } else { @{ frame_rate = '60'; resolution = 'default'; display_mode = 'window'; monitor = 'main'; stream_budget = 'default' }[$_] }; $o[$_] -ne $def })
                    $ok = ($bad.Count -eq 0) -and ($o['upscaler'] -eq 'fsr') -and ($o['dlss_dir'] -ne 'none')
                    Result $layout 'Reset page (PICTURE), second click' 'its options default; other pages and folders stay' $ok "not default: $($bad -join ','); upscaler=$($o['upscaler']) dlss_dir=$($o['dlss_dir'])"
                } else {
                    $bad = @($folderKeys | Where-Object { $o[$_] -ne $folderWords[$_] })
                    Result $layout 'Reset page (FOLDERS)' 'folders to their words' ($bad.Count -eq 0) "not reset: $($bad -join ',')"
                }
            }
            'base' { $d = Dry $c $ini; $baseIni = $ini; Result $layout 'options.ini after all of it' '-DryRun' $d.ok '' }
            { $_ -in 'play-x', 'play-s', 'play-x-intro', 'dry-run' } {
                $line = $r[2]
                $wantArgs = @{ 'play-x' = @(); 'play-s' = @('-SeriesS'); 'play-x-intro' = @('-Intro'); 'dry-run' = @('-DryRun') }[$what]
                $okLine = $line -like "powershell -NoProfile -ExecutionPolicy Bypass -File `"$($c.script)`"*"
                foreach ($a in '-SeriesS', '-Intro', '-DryRun') { if (($line -match " $a(\s|$)") -ne ($a -in $wantArgs)) { $okLine = $false } }
                # The very line, run with -DryRun (and without the pause), in cmd as the launcher would.
                Copy-Item $baseIni (Join-Path $c.root 'options.ini') -Force
                $run = ($line -replace ' \|\| \(pause & exit /b 1\)$', '' -replace ' & pause$', '')
                if ($run -notmatch ' -DryRun') { $run += ' -DryRun' }
                $cmdFile = Join-Path $c.base 'play-line.cmd'
                Set-Content -Encoding ascii $cmdFile "@$run"
                $out = @(cmd /c $cmdFile 2>&1 | ForEach-Object { "$_" })
                $head = ($out | Where-Object { $_ -like 'launch.ps1 *' } | Select-Object -First 1)
                $console = if ($what -eq 'play-s') { 'series-s' } else { 'series-x' }
                $skip = $what -ne 'play-x-intro'
                $okRun = ($head -match "--console $console") -and (($head -match '-skipToIIS') -eq $skip) -and ($head -match [regex]::Escape($c.game))
                Result $layout "$what button" 'the command it would start, run with -DryRun' ($okLine -and $okRun) "$line => $head"
            }
            { $_ -in 'logs', 'log', 'env-ini', 'zip-logs', 'runtime', 'open-presets' } {
                $want = @{ 'logs' = "open $($c.root)\logs"; 'log' = ''; 'env-ini' = "open $($c.root)\env.ini"; 'zip-logs' = "`"$($c.exe)`" zip-logs & pause"; 'runtime' = 'agility.ps1'; 'open-presets' = "open $($c.root)\presets" }[$what]
                $ok = if ($what -eq 'log') { $r[2] -eq '' } elseif ($what -eq 'runtime') { $r[2] -like "*agility.ps1*" } else { $r[2] -eq $want }
                Result $layout "$what button" 'what it would start or open' $ok "$($r[2])$(if ($what -eq 'log') { ' (no play.log yet: it says so)' })"
            }
            'program' {
                $raw = [IO.File]::ReadAllBytes((Join-Path $c.out 'game-dir.txt'))
                $txt = [Text.Encoding]::UTF8.GetString($raw).Trim([char]0xFEFF).Trim()
                Copy-Item (Join-Path $c.out 'game-dir.txt') (Join-Path $c.root 'game-dir.txt') -Force
                $d = Dry $c $baseIni
                Result $layout 'GAME Program Browse' 'game-dir.txt, -DryRun reads it' (($txt -eq $r[2]) -and $d.ok -and (($d.lines -join "`n") -match [regex]::Escape("game: $($r[2])"))) $txt
            }
            'status-ready' { Result $layout 'status pill: all ready' 'App::status' ($r[2] -eq 'none') $r[2] }
            'status-ready-again' { Result $layout 'status pill: ready again' 'App::status' ($r[2] -eq 'none') $r[2] }
            'status-bad-option' { Result $layout 'status pill: bad option' 'options.ini frame_rate = 500' ($r[2] -match 'frame_rate') $r[2] }
            'status-exe-missing' {
                $want = if ($layout -eq 'release') { 'Bin\larp.exe is missing' } else { 'Larp.exe is not built' }
                Result $layout 'status pill: larp.exe missing' 'larp.exe renamed away' ($r[2] -match [regex]::Escape($want)) $r[2]
            }
            'status-game-running' { Result $layout 'status pill: game running' 'game_running set' ($r[2] -match '^Later: Game running') $r[2] }
        }
        if ($o) { $prev = $o }
    }
}
$results.Insert(0, "layout`tfeature`thow checked`tresult`tdetail")
Set-Content -Encoding utf8 (Join-Path $Work 'results.tsv') $results
Write-Host "$($results.Count - 1) checks, $fails failed: $(Join-Path $Work 'results.tsv')"
exit $(if ($fails) { 1 } else { 0 })
