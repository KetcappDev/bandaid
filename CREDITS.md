# Credits

Bandaid is built on the work of the projects below. Their code in this tree stays under the licence each states;
where a source comment gave no licence, none is named here.

## Projects this tree contains code from

| Project | Licence | What came from it |
|---|---|---|
| larp | GPL-3.0-or-later | The base of the whole tree: loader, system library implementations, Direct3D 12 backend, shader translator, file formats. |
| larp-more-better | GPL-3.0-or-later | The tree this release was made from, and later additions: the in-game interface crates (`larp-ui`, `larp-ui-d3d12`, `larp-ingame-ui`), store provenance, narrow barriers and the fast-clear zeroing, mip paging and its helpers, card-side untiling, the pack-file pipeline cache, the HDR join, button prompts, the `bindings.ini` input layer, the launch options; the shader translator changes of 0.6.3 (tiled shadow cascades, one-wave group memory, ray tile sorting). |
| LarpCeption | GPL-3.0 | The engine micro-optimisation levers in `apps/larp/src/rage_opt.rs`. |
| Delusion-experimental / DelusionFix | GPL-3.0 | Draw-path root view cache, upload blocks in mapped memory, streamed-geometry addresses, work balancing, the performance switch group, resident pipeline sharing, card-side detile reads. |
| larp-dilih | GPL-3.0-or-later | Thread budget (`cpus.rs`), driver shader cache trim, view-pass catch-up, the asynchronous compile and pipeline-skip rules. |
| DropItLikeItsHot | GPL-3.0-or-later | The processor budget rule, heap catch-up, storage request ordering. |
| Darner | GPL-3.0 | Mouse camera and radial wheel handling, deadzone curve, audio ring switches, the F1 menu look, the descriptor lock benchmark, the placed-view leak fix, legacy environment fallbacks. |
| jaxe | GPL-3.0 | XeSS frame generation, the ahead-of-frame view-heap pass, in-place reads of the fed heap. |
| op-lite | GPL-3.0 | The `oplite` look of the menu and performance panels (`overlay/oplite`, the `larp-egui` look's colours). |
| Vodka | GPL-3.0-or-later | DXIL optimisation passes, the early-translation chunking idea, the V-Sync switch; the video memory figures of the F10 menu's card (output size, DLSS mode, Ray Reconstruction, frame generation, as measured on an 8 GB card). |
| VIctory / ReVIctory | not stated | Samplers held in views. |
| cnf-extras | GPL-3.0-or-later | Descriptor set names and the live view-shape mode. |
| AMER | not stated | The present queue and native frame generation pacing. |
| Kelvaroq | not stated | The host memory floor. |
| larp (rr-release fork) | GPL-3.0-or-later | Ray Reconstruction hit-distance snapshot. |
| RHI | GPL-3.0 | The HDR auto-toggle idea. |
| larp-framegen and the "ultimate" fork | GPL-3.0-or-later | Streamline frame generation paths (`skodar.rs`, `slfg.rs`). |
| larp-amd | not stated | The many-views bound in `watch.rs`. |
| GIMZZY's larp fork | not stated | The memory saver, the WASAPI buffer floor. |
| Native-Runtime-AMD | not stated | Bounded-loop and finite-multiply shader passes. |
| LLVM (AMDGPU back end), Mesa (`nir_lower_idiv`) | Apache-2.0 WITH LLVM-exception, MIT | The lowerings the instruction reverter recognises and puts back (`crates/larp-shader/src/emit/bitcode/opt/revert.rs`) were read from their sources. |
| VIscosity | GPL-3.0 | DualShock reader and rumble reports (`hid.rs` by marquezini). |
| VIctory-xmem | not stated | DualSense haptics. |
| native-truekeys | not stated | The default keyboard and mouse bindings layout. |

Individual contributions named in the sources: Bruno Magalhães (shader IR jumps and phi copies), slatefield
(sparse register-set walk), hodenbaer, C-GDev (movie skip, after an idea from XCL), maxdoorman (weather fix,
GPL-3.0-or-later), Zettrox (controller hold), TrustNo1, MrEikka, MackarelGhost, staticman256, cool_fox.

## Third-party code and assets

| Component | Licence | Where |
|---|---|---|
| egui 0.38 (`egui`, `epaint`, `emath`, `ecolor`; Emil Ernerfeldt and contributors) | MIT or Apache-2.0 | The crates' own licence files (`Cargo.lock`); drawn by `crates/larp-egui` |
| Inter 4.1 | SIL Open Font License 1.1 | `third-party/inter-4.1/LICENSE.txt`, `crates/larp-ui/assets/fonts/Inter-LICENSE.txt` |
| libdeflate 1.27 | MIT | `third-party/libdeflate-1.27/COPYING` |
| D3D12 Memory Allocator (AMD) | MIT | `crates/larp-gpu/d3d12ma/LICENSE.txt`, `NOTICES.txt` |
| NVIDIA Image Scaling | MIT | `crates/larp-gpu/src/nis/LICENSE.txt` |
| RenoDX shader library | MIT | `shaders/hdr/renodx/LICENSE`, `shaders/replace/renodx/LICENSE` |
| libopus (prebuilt `crates/larp-hle/lib/opus.lib`) | BSD-3-Clause | |
| FFmpeg `wmaprodec` / `wmaprodata` (followed and converted for the XMA decoder) | LGPL-2.1-or-later | `crates/larp-formats/src/xma*` |
| Rust crates from crates.io | each its own (see `Cargo.lock`) | |
