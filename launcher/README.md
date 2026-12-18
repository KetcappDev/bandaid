# Bandaid launcher

The game's launcher: options.ini, presets, game-dir.txt and the start of the game through `bin\launch.ps1`, made
for the mouse, with keyboard control (arrows, Enter/Space, Tab, Esc, Backspace/Delete to reset, Ctrl+Tab between
pages, Ctrl+Plus/Minus/0 to zoom). Built with egui (eframe, glow).

Build (from this folder):

    cargo build --release

The program is `target\release\Bandaid.exe`; put it at the top of a release folder (beside `bin\`).
`checks\feature-check.ps1` runs every row and action on scratch copies of a folder; see its head.
