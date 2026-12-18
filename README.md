# Bandaid

Bandaid is a translation layer that runs a console game's program on a Windows PC. It loads the title's
executable, provides the console system libraries the title calls, and translates its Direct3D 12 work and its
shaders for desktop graphics cards. The program is `larp.exe`; the Rust crates are named `larp-*`.

Bandaid contains no game files. You need your own copy of the game.

## Source layout

- `apps/larp/`: the `larp` program (loader, title start-up, hooks, command line).
- `crates/`: the runtime libraries: system library implementations (`larp-hle`), the Direct3D 12 backend
  (`larp-gpu`), the shader translator (`larp-shader`), file formats, the in-game menus (`larp-egui`, `larp-ui*`).
- `shaders/`: replacement and HDR shaders, compiled by the build with `dxc`.
- `scripts/`: `launch.ps1` (starts the game) and `agility.ps1` (fetches the D3D12 Agility SDK runtime).
- `docs/`: the command line, the `LARP_*` switches, and controls.
- `third-party/`: vendored libraries, each with its licence.

## Build

Requirements: Windows x64, the Rust toolchain pinned in `rust-toolchain.toml`, the MSVC build tools and the
Windows SDK (its `dxc` compiles the shaders; set `DXC` to use another one).

```
cargo build --release -p larp
```

This writes `target\release\larp.exe` and compiles the replacement shaders into `target\shader-replace\`
(the release package ships none of them: its play set runs every shader as translated).
Then fetch the D3D12 Agility SDK runtime once (it is checked against its SHA-256 and Microsoft's signature):

```
powershell -ExecutionPolicy Bypass -File scripts\agility.ps1
```

The launcher (`Bandaid.exe`) is built in `launcher\` (`cargo build --release` there). To lay out a binary
release folder from both builds:

```
powershell -ExecutionPolicy Bypass -File scripts\make-release.ps1 -Out <new folder> -Libs <folder>
```

`-Libs` names a folder with what is not built here: `D3D12\`, `dlss\`, `fsr\`, `streamline\` and the three MSVC
runtime DLLs (an earlier release's `bin\` will do). The extra files of the release (`Play.cmd`,
`Play Series S.cmd`, `README.txt`, `THIRD-PARTY.txt`, `version.json`) are in `packaging\release\`.

## Launch

1. Put the game's folder (the one with its `.exe`) in `game-dir.txt`.
2. Look through `options.ini` (frame rate, resolution, upscaler, folders and so on). `play-set.txt` holds the
   default speed-up switches; `env.ini` takes extra `LARP_*` switches, set last.
3. Start the game:

```
powershell -ExecutionPolicy Bypass -File scripts\launch.ps1 [-SeriesS] [-Intro]
```

The log is written to `logs\play.log`. In the game, F10 opens the settings menu and F9 the performance panel.

## Licence

Bandaid is free software under the GNU General Public License, version 3 or later (`LICENSE`). It builds on
other GPL projects, listed in `CREDITS.md`. Vendored third-party code keeps its own licence, next to it.
