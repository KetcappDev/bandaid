# Starts the game with larp (target\release\larp.exe) in its window and waits for it to end. Started by a
# launcher or by hand:
#   powershell -ExecutionPolicy Bypass -File scripts\launch.ps1 [-SeriesS] [-Intro]
# -SeriesS: the game sees an Xbox Series S (else a Series X). -Intro: the game's intro video plays.
#
# Read at each launch, all beside the folder this script is in:
#   game-dir.txt  the game's folder or its program, on the first line that is not a # comment;
#   play-set.txt  the default speed-ups, one LARP_ switch a line (options.ini's play_set = off skips them);
#   options.ini   the launch options (key = value, ; starts a comment);
#   env.ini       free LARP_ lines, set last, over all of the above (an empty value takes a switch away).
# The log is logs\play.log (written anew at each launch). The shader cache and the game's saves and settings go
# where options.ini says: by default the shared shader cache
# (%LOCALAPPDATA%\larp-epoch3-frontier\cache-v06, kept across installs) and larp's own data folder.
#
# Nothing here changes a Windows setting, asks for administrator rights or downloads anything.
param([switch]$Intro, [switch]$SeriesS, [switch]$DryRun)
# -DryRun: prints the command and every LARP_ switch it would start with, and starts nothing.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $PSScriptRoot
# A release keeps larp.exe beside this script (bin\); a source tree builds it into target\release.
$exe = Join-Path $PSScriptRoot 'larp.exe'
if (-not (Test-Path $exe)) { $exe = Join-Path $here 'target\release\larp.exe' }
if (-not (Test-Path $exe)) { throw "no $exe`: build it first (cargo build --release -p larp)" }
$core = Join-Path (Split-Path -Parent $exe) 'D3D12\D3D12Core.dll'
if (-not (Test-Path $core)) { throw "no ${core}: scripts\agility.ps1 fetches it" }

$gameFile = Join-Path $here 'game-dir.txt'
if (-not (Test-Path $gameFile)) { throw 'no game-dir.txt: put the game''s folder in it first' }
$title = @(Get-Content $gameFile | ForEach-Object { $_.Trim([char]0xFEFF).Trim() } | Where-Object { $_ -and -not $_.StartsWith('#') })[0]
if (-not $title) { throw "${gameFile}: put the game's folder (or its program) on a line of its own" }
if (Test-Path $title -PathType Container) {
    $programs = @(Get-ChildItem $title -Filter *.exe -File)
    if ($programs.Count -ne 1) { throw "not one .exe in ${title}: choose the game's program again" }
    $title = $programs[0].FullName
}
if (-not (Test-Path $title -PathType Leaf)) { throw "no game at ${title}: choose the game's program again" }

# options.ini: `key = value` lines. A key left out keeps the value below.
$ini = Join-Path $here 'options.ini'
$opt = @{ frame_rate = '60'; stream_budget = 'default'; warm_up = 'used'; mfg_unlocker = 'off'; resolution = 'default'; display_mode = 'window'; monitor = 'main'; priority = 'high'; ds_triggers = 'auto'; ds_lightbar = 'default'; cache_dir = 'default'; data_dir = 'default'; fresh_save = 'off'; dlss_dir = 'none'; fsr_dir = 'none'; streamline_dir = 'none' }

# The other options: each key's default, its values, and the switches a value sets (a value with none
# leaves the program's own or the F10 menu's choice).
function Same([string]$name, [string[]]$values) { $s = @{}; foreach ($v in $values) { $s[$v] = @($name, $v) }; $s }
function OnOff([string]$name) { @{ 'on' = @($name, '1'); 'off' = @($name, '0') } }
$extra = [ordered]@{
    first_person = @{ default = 'default'; values = @('default', 'off', 'on'); sets = @{ 'off' = @('LARP_FIRST_PERSON', '0'); 'on' = @('LARP_FIRST_PERSON', '1') } }
    nvapi_cvv = @{ default = 'off'; values = @('off', 'on'); sets = @{ 'on' = @('LARP_CVV', '1') } }
    hdr = @{ default = 'off'; values = @('off', 'on'); sets = @{ 'on' = @('LARP_HDR', '1') } }
    # larp turns Windows' HDR on for itself unless LARP_HDR_AUTO=0: off (the default here) leaves Windows' setting alone.
    hdr_auto = @{ default = 'off'; values = @('off', 'on'); sets = @{ 'off' = @('LARP_HDR_AUTO', '0') } }
    hdr_paper_white = @{ default = '150'; values = @('80', '100', '150', '200', '250', '300', '400'); sets = (Same 'LARP_HDR_PAPER_WHITE' @('80', '100', '150', '200', '250', '300', '400')) }
    hdr_max_nits = @{ default = 'display'; values = @('display', '400', '600', '800', '1000', '1500', '2000', '4000'); sets = (Same 'LARP_HDR_MAX_NITS' @('400', '600', '800', '1000', '1500', '2000', '4000')) }
    hdr_tonemap = @{ default = 'game'; values = @('game', 'renodrt', 'renodx', 'psychov', 'aces', 'dice', 'reinhard', 'off'); sets = (Same 'LARP_HDR_TONEMAP' @('renodrt', 'renodx', 'psychov', 'aces', 'dice', 'reinhard', 'off')) }
    hud_placement = @{ default = 'default'; values = @('default', 'centered', 'edges'); sets = @{ 'centered' = @('LARP_HUD_PLACEMENT', 'centered'); 'edges' = @('LARP_HUD_PLACEMENT', 'screen edges') } }
    hud_scale = @{ default = 'default'; values = @('default', '50%', '75%', '100%', '125%', '150%'); sets = (Same 'LARP_HUD_SCALE' @('50%', '75%', '100%', '125%', '150%')) }
    vsync = @{ default = 'default'; values = @('default', 'on', 'off'); sets = (OnOff 'LARP_VSYNC') }
    no_tearing = @{ default = 'default'; values = @('default', 'on', 'off'); sets = (OnOff 'LARP_NO_TEARING') }
    background_fps = @{ default = 'default'; values = @('default', 'off', '10', '15', '30', '60'); sets = (Same 'LARP_UNFOCUSED_FPS' @('off', '10', '15', '30', '60')) }
    view_distance = @{ default = '1.00'; values = @('0.75', '1.00', '1.25', '1.50', '2.00'); sets = (Same 'LARP_LOD_SCALE_DEFAULT' @('0.75', '1.25', '1.50', '2.00')) }
    upscaler = @{ default = 'default'; values = @('default', 'dlss', 'dlss-rr', 'fsr', 'dittosr', 'off'); sets = (Same 'LARP_UPSCALER' @('dlss', 'dlss-rr', 'fsr', 'dittosr', 'off')) }
    upscaler_quality = @{ default = 'default'; values = @('default', 'dlaa', 'ultra-quality', 'quality', 'balanced', 'performance', 'ultra-performance'); sets = @{ 'dlaa' = @('LARP_UPSCALER_SCALE', '1'); 'ultra-quality' = @('LARP_UPSCALER_SCALE', '0.77'); 'quality' = @('LARP_UPSCALER_SCALE', '0.6667'); 'balanced' = @('LARP_UPSCALER_SCALE', '0.58'); 'performance' = @('LARP_UPSCALER_SCALE', '0.5'); 'ultra-performance' = @('LARP_UPSCALER_SCALE', '0.3334') } }
    dlss_preset = @{ default = 'default'; values = @('default', 'j', 'k', 'l', 'm'); sets = (Same 'LARP_DLSS_PRESET' @('j', 'k', 'l', 'm')) }
    sharpening = @{ default = 'default'; values = @('default', 'off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1'); sets = (Same 'LARP_SHARPENING' @('off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1')) }
    rr_model = @{ default = 'default'; values = @('default', 'd', 'e', 'f'); sets = (Same 'LARP_DLSS_RR_PRESET' @('d', 'e', 'f')) }
    frame_generation = @{ default = 'default'; values = @('default', 'off', '2x', '3x', '4x'); sets = (Same 'LARP_FRAME_GENERATION' @('off', '2x', '3x', '4x')) }
    frame_generator = @{ default = 'default'; values = @('default', 'dlss', 'fsr', 'mvfg', 'ditto', 'skodar'); sets = (Same 'LARP_FRAME_GENERATOR' @('dlss', 'fsr', 'mvfg', 'ditto', 'skodar')) }
    fg_backend = @{ default = 'native'; values = @('native', 'streamline'); sets = @{ 'streamline' = @('LARP_FG_BACKEND', 'streamline') } }
    fg_target = @{ default = 'off'; values = @('off', 'auto', '60', '90', '120', '144', '165', '240'); sets = (Same 'LARP_FG_TARGET' @('auto', '60', '90', '120', '144', '165', '240')) }
    fg_min_fps = @{ default = 'off'; values = @('off', '30', '40', '50', '60'); sets = (Same 'LARP_FG_MIN_FPS' @('30', '40', '50', '60')) }
    rt_experimental = @{ default = 'default'; values = @('default', 'off', 'on'); sets = (Same 'LARP_RT_EXPERIMENTAL' @('off', 'on')) }
    rt_ultra = @{ default = 'default'; values = @('default', 'off', 'auto', 'crisp', 'max', 'raw', 'rr'); sets = (Same 'LARP_RT_ULTRA' @('off', 'auto', 'crisp', 'max', 'raw', 'rr')) }
    rt_q3_probes = @{ default = 'default'; values = @('default', '32', '16', '8'); sets = (Same 'LARP_RT_Q3_PROBES' @('32', '16', '8')) }
    rr_rt_blend = @{ default = 'default'; values = @('default', 'off', '0', '0.5', '0.75'); sets = (Same 'LARP_RR_RT_BLEND' @('0', '0.5', '0.75')) }
    hair_tile_shadows = @{ default = 'default'; values = @('default', 'on', 'off'); sets = (OnOff 'LARP_HAIR_TILE_SHADOWS') }
    weather_fix = @{ default = 'default'; values = @('default', 'on', 'off'); sets = (OnOff 'LARP_WEATHER_FIX') }
    aniso_16 = @{ default = 'default'; values = @('default', 'on', 'off'); sets = (OnOff 'LARP_ANISO_16') }
    kept_textures = @{ default = 'default'; values = @('default', '512', '1024', '2048', '4096'); sets = (Same 'LARP_KEPT_MIPS_MB' @('512', '1024', '2048', '4096')) }
    exposure = @{ default = 'default'; values = @('default', '-2.0', '-1.5', '-1.0', '-0.75', '-0.5', '-0.25', '0.0', '+0.25', '+0.5', '+0.75', '+1.0', '+1.5', '+2.0'); sets = @{ '-2.0' = @('LARP_EXPOSURE', '-2.0'); '-1.5' = @('LARP_EXPOSURE', '-1.5'); '-1.0' = @('LARP_EXPOSURE', '-1.0'); '-0.75' = @('LARP_EXPOSURE', '-0.75'); '-0.5' = @('LARP_EXPOSURE', '-0.5'); '-0.25' = @('LARP_EXPOSURE', '-0.25'); '0.0' = @('LARP_EXPOSURE', '0.0'); '+0.25' = @('LARP_EXPOSURE', '0.25'); '+0.5' = @('LARP_EXPOSURE', '0.5'); '+0.75' = @('LARP_EXPOSURE', '0.75'); '+1.0' = @('LARP_EXPOSURE', '1.0'); '+1.5' = @('LARP_EXPOSURE', '1.5'); '+2.0' = @('LARP_EXPOSURE', '2.0') } }
    texture_detail = @{ default = 'default'; values = @('default', 'full', '1-down', '2-down'); sets = @{ 'full' = @('LARP_TEXTURE_DETAIL', '0'); '1-down' = @('LARP_TEXTURE_DETAIL', '1'); '2-down' = @('LARP_TEXTURE_DETAIL', '2') } }
    vignette = @{ default = 'on'; values = @('on', 'off'); sets = @{ 'off' = @('LARP_VIGNETTE', '0', 'LARP_HDR_VIGNETTE', '0') } }
    # The two depth-of-field pipelines left out; added to any the play set skips.
    depth_of_field = @{ default = 'on'; values = @('on', 'off'); sets = @{ 'off' = @('+LARP_SKIP_PIPELINES', '456f02b52910aabc,03c01507703d7449') } }
    ds_haptics = @{ default = 'default'; values = @('default', 'off'); sets = @{ 'off' = @('LARP_DS_HAPTICS', 'off') } }
    ds_haptics_gain = @{ default = 'default'; values = @('default', '8', '12', '16', '20', '24'); sets = (Same 'LARP_HAPTICS_GAIN_DB' @('8', '12', '16', '20', '24')) }
    ds_trigger_strength = @{ default = 'default'; values = @('default', 'strong', 'medium', 'weak', 'off'); sets = (Same 'LARP_DS_TRIGGER_STRENGTH' @('strong', 'medium', 'weak', 'off')) }
    ds_trigger_rumble = @{ default = 'default'; values = @('default', 'wall'); sets = @{ 'wall' = @('LARP_DS_TRIGGER_RUMBLE', 'wall') } }
    mouse_sensitivity = @{ default = 'default'; values = @('0.1', '0.25', '0.5', '0.75', 'default', '1.25', '1.5', '2', '3'); sets = (Same 'LARP_MOUSE_SENS' @('0.1', '0.25', '0.5', '0.75', '1.25', '1.5', '2', '3')) }
    mouse_invert = @{ default = 'off'; values = @('off', 'on'); sets = @{ 'on' = @('LARP_MOUSE_INVERT_Y', '1') } }
    vehicle_camera = @{ default = 'auto'; values = @('auto', 'off', 'on'); sets = @{ 'off' = @('LARP_VEHICLE_AUTO_CENTER', 'off'); 'on' = @('LARP_VEHICLE_AUTO_CENTER', 'on') } }
    prompts = @{ default = 'auto'; values = @('auto', 'keys', 'playstation', 'xbox'); sets = (Same 'LARP_PROMPTS' @('keys', 'playstation', 'xbox')) }
    movies = @{ default = 'play'; values = @('play', 'intro', 'logos', 'all'); sets = @{ 'intro' = @('LARP_SKIP_INTRO', '1'); 'logos' = @('LARP_SKIP_BINK', '1'); 'all' = @('LARP_SKIP_BINK', 'all') } }
    log_level = @{ default = 'full'; values = @('full', 'warnings'); sets = @{ 'warnings' = @('LARP_LOG', 'warn') } }
    gpu_debug = @{ default = 'off'; values = @('off', 'on'); sets = @{ 'on' = @('LARP_D3D12_DRED', '1') } }
    play_set = @{ default = 'on'; values = @('on', 'off'); sets = @{} }
    # An empty value takes the switch away (the play set's).
    overlay = @{ default = 'on'; values = @('on', 'off'); sets = @{ 'on' = @('LARP_PERF_OVERLAY', '1'); 'off' = @('LARP_PERF_OVERLAY', '') } }
    menu_look = @{ default = 'oplite'; values = @('oplite', 'ours'); sets = @{ 'oplite' = @('LARP_MENU_LOOK', 'oplite'); 'ours' = @('LARP_MENU_LOOK', '') } }
}
foreach ($k in $extra.Keys) { $opt[$k] = $extra[$k].default }
if (Test-Path $ini) {
    foreach ($line in Get-Content $ini) {
        $t = ($line -replace '[;#].*$', '').Trim().Trim([char]0xFEFF)
        if (-not $t) { continue }
        $k, $v = $t -split '=', 2 | ForEach-Object { $_.Trim() }
        $k = $k.ToLowerInvariant()
        if ($null -eq $v -or -not $opt.ContainsKey($k)) { throw "${ini}: not an option: $line" }
        $opt[$k] = $v.Trim('"')
    }
}
foreach ($k in $extra.Keys) {
    if ($opt[$k] -notin $extra[$k].values) { throw "${ini}: $k is one of $($extra[$k].values -join ', '), not $($opt[$k])" }
}
$checks = @(
    @('frame_rate', '^(unlimited|[2-9][0-9]|1[0-3][0-9]|14[0-4])$', '20 to 144 or unlimited'),
    @('stream_budget', '^(default|[1-9][0-9]{0,6})$', 'default or a number of MB (as 2000)'),
    @('monitor', '^(main|[1-9][0-9]?)$', 'main or a display''s number (as 2)'),
    @('priority', '^(normal|above|high)$', 'normal, above or high'),
    @('ds_triggers', '^(auto|on|off)$', 'auto, on or off'),
    @('ds_lightbar', '^(default|red|amber|white|magenta|off)$', 'default, red, amber, white, magenta or off'),
    @('display_mode', '^(window|borderless)$', 'window or borderless'),
    @('mfg_unlocker', '^(off|on)$', 'off or on'),
    @('warm_up', '^(used|all)$', 'used or all'),
    @('resolution', '^(default|[1-9][0-9]{2,4}x[1-9][0-9]{2,4})$', 'default or a size (as 1920x1080)')
)
foreach ($c in $checks) { if ($opt[$c[0]] -notmatch $c[1]) { throw "${ini}: $($c[0]) is $($c[2]), not $($opt[$c[0]])" } }

# Only these files' settings: no LARP_ switch is taken over from the shell this is started in.
Get-ChildItem env:LARP_* | ForEach-Object { Remove-Item "env:$($_.Name)" }
function Set-Switch([string]$name, [string]$value) {
    if ($name.StartsWith('+')) {
        # Added to the list the switch already has (comma-separated).
        $name = $name.Substring(1)
        $now = [Environment]::GetEnvironmentVariable($name)
        if ($now) { $value = "$now,$value" }
    }
    if ($value -eq '') { Remove-Item "env:$name" -ErrorAction SilentlyContinue } else { Set-Item "env:$name" $value }
}
# 1. The play set: the speed-ups (play-set.txt), unless play_set = off.
$playSet = Join-Path $here 'play-set.txt'
if ($opt['play_set'] -eq 'on') {
    if (-not (Test-Path $playSet)) { throw "no ${playSet}: it holds the play set (or set play_set = off in options.ini)" }
    foreach ($line in Get-Content $playSet) { if ($line -match '^\s*(LARP_[A-Z0-9_]+)=(.*?)\s*$') { Set-Switch $matches[1] $matches[2] } }
}
# 2. options.ini. A folder given relative (as libs\dlss) is under this folder, wherever the game is started from.
foreach ($k in 'cache_dir', 'data_dir', 'fresh_save', 'dlss_dir', 'fsr_dir', 'streamline_dir') {
    if ($opt[$k] -notin 'default', 'none', 'off' -and -not [IO.Path]::IsPathRooted($opt[$k])) { $opt[$k] = Join-Path $here $opt[$k] }
}
$env:LARP_FRAME_RATE = $opt['frame_rate']
if ($opt['warm_up'] -eq 'all') { $env:LARP_WARM = 'all' }
if ($opt['mfg_unlocker'] -eq 'on') { $env:LARP_MFG_UNLOCKER = '1' }
if ($opt['display_mode'] -eq 'borderless') { $env:LARP_DISPLAY_MODE = 'borderless' }
if ($opt['monitor'] -ne 'main') { $env:LARP_MONITOR = $opt['monitor'] }
if ($opt['ds_triggers'] -eq 'on') { $env:LARP_DS_TRIGGERS = '1' } elseif ($opt['ds_triggers'] -eq 'off') { $env:LARP_DS_TRIGGERS = '0' }
if ($opt['ds_lightbar'] -ne 'default') { $env:LARP_DS_LIGHTBAR = $opt['ds_lightbar'] }
foreach ($k in $extra.Keys) {
    $set = $extra[$k].sets[$opt[$k].ToLowerInvariant()]
    for ($i = 0; $set -and $i -lt $set.Count; $i += 2) { Set-Switch $set[$i] $set[$i + 1] }
}
if ($opt['resolution'] -ne 'default') { $env:LARP_RESOLUTION = $opt['resolution'] }
if ($opt['cache_dir'] -ne 'default') {
    $env:LARP_CACHE_DIR = $opt['cache_dir']
} elseif ($env:LOCALAPPDATA) {
    # The shared shader cache, kept across installs, so shaders compiled before are used here too;
    # larp's own folder if that one cannot be written.
    $shared = Join-Path (Join-Path $env:LOCALAPPDATA 'larp-epoch3-frontier') 'cache-v06'
    try {
        [void][IO.Directory]::CreateDirectory($shared)
        $probe = Join-Path $shared ('.write-test-' + [guid]::NewGuid())
        [IO.File]::WriteAllText($probe, '')
        [IO.File]::Delete($probe)
        $env:LARP_CACHE_DIR = $shared
    } catch { Write-Host "cache: $shared cannot be written; larp's own folder is used" }
}
if ($opt['data_dir'] -ne 'default') { $env:LARP_DATA_DIR = $opt['data_dir'] }
if ($opt['dlss_dir'] -notin 'none', 'default') { $env:LARP_DLSS_PATH = $opt['dlss_dir'] }
if ($opt['fsr_dir'] -notin 'none', 'default') { $env:LARP_FSR_PATH = $opt['fsr_dir'] }
# NVIDIA Streamline's folder (sl.interposer.dll): for Skodar and Streamline frame generation. Without it they look in
# streamline beside larp.exe.
if ($opt['streamline_dir'] -notin 'none', 'default') {
    if (-not (Test-Path (Join-Path $opt['streamline_dir'] 'sl.interposer.dll'))) { Write-Host "streamline_dir: no sl.interposer.dll in $($opt['streamline_dir'])" }
    $env:LARP_STREAMLINE_DIR = $opt['streamline_dir']
    $env:LARP_SKODAR_PATH = $opt['streamline_dir']
}
# 3. env.ini: free LARP_ lines, last.
$envIni = Join-Path $here 'env.ini'
$own = 0
if (Test-Path $envIni) {
    foreach ($line in Get-Content $envIni) {
        if ($line -match '^\s*(LARP_[A-Z0-9_]+)\s*=\s*(.*?)\s*$') { Set-Switch $matches[1] $matches[2]; $own++ }
    }
}

# fresh_save: a save folder (with 7952987A\saves in it) whose saves are put back into
# the data folder before every launch, so each run starts from the same save, never one played forward (the game's
# autosave and the profile it writes go away). Only with a data_dir of its own: larp's shared folder
# (%LOCALAPPDATA%\larp\data) may hold real progress, so it is never rewritten. off: the saves are left as they are.
if ($opt['fresh_save'] -ne 'off') {
    if ($opt['data_dir'] -eq 'default') { throw "${ini}: fresh_save needs a data_dir of its own (it rewrites the saves there)" }
    $from = Join-Path $opt['fresh_save'] '7952987A\saves'
    if (-not (Test-Path $from -PathType Container)) { throw "${ini}: fresh_save: no $from" }
    $to = Join-Path $opt['data_dir'] '7952987A\saves'
    # The first time, the data folder gets the save folder's settings and storage as well (later launches keep yours).
    if (-not (Test-Path (Join-Path $opt['data_dir'] '7952987A\settings.ini'))) {
        robocopy $opt['fresh_save'] $opt['data_dir'] /E /A-:R /XD saves /NFL /NDL /NJH /NJS /NP | Out-Null
    }
    robocopy $from $to /MIR /A-:R /COPY:DT /DCOPY:T /NFL /NDL /NJH /NJS /NP | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "fresh_save: copying $from to $to failed (robocopy $LASTEXITCODE)" }
    Write-Host "saves: put back from $from"
}
$logs = Join-Path $here 'logs'
New-Item -ItemType Directory -Force $logs | Out-Null
$log = Join-Path $logs 'play.log'
Set-Location $here
$console = if ($SeriesS) { 'series-s' } else { 'series-x' }
$args_ = @('run', "`"$title`"", '--execute', '--console', $console)
if ($opt['stream_budget'] -ne 'default') { $args_ += @('--stream-budget', $opt['stream_budget']) }
$args_ += '--'
if (-not $Intro) { $args_ += '-skipToIIS' }
Write-Host "game: $title, as an Xbox Series $(if ($SeriesS) { 'S' } else { 'X' })"
Write-Host "options.ini: $($opt['frame_rate']) frames a second, resolution $($opt['resolution']), stream budget $($opt['stream_budget']); play set $($opt['play_set']); env.ini: $own lines"
Write-Host "cache: $(if ($env:LARP_CACHE_DIR) { $env:LARP_CACHE_DIR } else { 'larp''s own (%LOCALAPPDATA%\larp\cache)' })"
Write-Host "log:  $log"
# The switches this launch set, at the log's head (the program's output follows).
$head = @("launch.ps1 $(Get-Date -Format s): $exe $($args_ -join ' ')") + @(Get-ChildItem env:LARP_* | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" })
Set-Content -Encoding utf8 "$log.head" $head
if ($DryRun) { Get-Content "$log.head"; Remove-Item -LiteralPath "$log.head"; exit 0 }
$p = Start-Process -FilePath $exe -ArgumentList $args_ -NoNewWindow -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$log.err"
$null = $p.Handle
# priority: the game's process priority class (options.ini; normal leaves Windows' own).
if ($opt['priority'] -ne 'normal') {
    try { $p.PriorityClass = $(if ($opt['priority'] -eq 'high') { 'High' } else { 'AboveNormal' }) }
    catch { Write-Host "priority: not set ($($_.Exception.Message))" }
}
$p.WaitForExit()
$body = @(Get-Content $log) + @(Get-Content "$log.err")
Set-Content -Encoding utf8 $log (@(Get-Content "$log.head") + '' + $body)
Remove-Item -LiteralPath "$log.err", "$log.head"
Write-Host "exit $($p.ExitCode)"
exit $p.ExitCode
