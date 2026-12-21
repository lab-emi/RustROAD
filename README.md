<p align="center">
  <img src="docs/assets/rustroad-wordmark.svg" alt="RustROAD — Place, CTS, route &amp; GDSII" width="360">
</p>

<p align="center">
  <strong>Clean-room, pure-Rust physical implementation engine: auto macro placement, multi-VDD PDN, placement, CTS, in-memory resizer, routing, antenna closure, IR-drop/EM, metal fill, and DBU-exact GDSII/LEF.</strong><br>
  14.3×–42.3× faster routing+antenna vs OpenROAD 26Q4 · 217× faster GDS vs Magic · Powers 21.8×–29.1× same-host Apple M6 E2E (0% GPU) · 106k/526k scale in ≤ 0.53 GiB<br><br>
  <a href="https://lab-emi.github.io/RustEDA/modules/rustroad/">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="https://lab-emi.github.io/RustEDA/benchmarks/multi-design/">Apple M6 Benchmarks</a> ·
  <a href="docs/development-status.md">Development Status</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustroad-banner.svg">
  <img src="docs/assets/rustroad-banner.gif" alt="RustROAD pipeline: mapped netlist and LEF inputs through row placement, CTS, detailed routing, RC extraction, and GDSII streamout" width="1200">
</picture>

## Why RustROAD?

In native open-source RTL-to-GDS stacks (**OpenROAD 26Q4** + **KLayout** / **Magic**), physical routing (`76–258 s`) and GDSII streamout (`68.5 s` in Magic on SKY130A) dominate turnaround time — up to **49% of total E2E runtime** on Apple M6. **RustROAD** rebuilds the entire physical back end from scratch in **pure Rust with exact `i64` integer database units (DBU)** across **IHP SG13G2**, **SKY130A**, and **GF180MCU D**:

- **14.3×–42.3× Faster Full-Chip Routing+Antenna & 21.8×–29.1× Same-Host Apple M6 E2E (`0% GPU` / `100% CPU`)**: Measured head-to-head on the exact same Apple M6 Mac (`12` cores, `32 GiB` UMA, `macOS 27.2.1 arm64`, LLVM `rustc 1.100.0`) against native unmodified `OpenROAD 26Q4` (using exact LibreLane 3.0.17 `tracks.info`, dynamic `PL_TARGET_DENSITY = util + 0.10`, official PDN pitches, and `12` threads), `RustROAD` closes placement+CTS+in-memory resizing in **`1.89–3.47 s` (`1.15×–1.44×`)**, detailed routing+antenna closure in **`3.08–7.51 s` (`14.3×–42.3×` vs OpenROAD's `76.2–257.6 s`)**, and GDSII export in **`0.24–0.35 s` (`3.4×` vs KLayout / `217.4×` vs Magic's `68.5 s`)** — powering **`21.8×–29.1×` same-host E2E (`8.83–19.72 s`)** and **`17.2×–27.0×` RTL→GDS**, with **`+8.8%` to `+39.0%` higher Fmax**, **`0/0/0` DRVs** on 3 of 4 chips (vs `1,807` and `3,040` DRVs in OpenROAD), **`0` external KLayout/Magic DRC & antenna**, and **`1.14×–1.56×` lower peak RSS**.
- **Auto Macro Placement (`rustroad macro-place`, CPU `0% GPU`)**: Multi-level flat-CSR dataflow clustering + deterministic `SplitMix64` mixed-size SA + peripheral/IO affinity + exact-DBU legalization, automatic `cut-rows`, and halos — beating hand-placed references by **−2.0% to −25.5% HPWL** and **+18.0% to +19.9% Fmax** across 2/8/16-macro benchmarks with `0/103` live `RustDRC`.
- **Multi-VDD Hierarchical PDN (`rustroad pdn`) & Metal GPU IR-Drop/EM Solver (`rustroad ir-drop`)**: Declarative `rustroad.pdn.v1` single-VDD & dual-VDD (`VDD_CORE`/`VDD_AON` + `LVLSHIFT`/`ISO`) grid generation with built-in static/transient IR-drop and electromigration solving consuming multi-corner `RustSTA` VCD power reports (`5/5` live CLI mutants + `10/10` PDN/EM fault mutants caught). While in-flow small/medium chip IR-drop (`< 250k` nodes) runs **100% CPU (`0% GPU`)**, Apple M6 mixed-precision **Metal CSR-PCG** with exact `f64` defect correction solves a **250k-node PDN in `92.7 ms`** (**`3.30×` vs 12T / `4.02×` vs 2T CPU**) to **`1.11e-16 V`** (1 ULP) agreement with CPU `f64`.
- **In-Memory Physical Resizer (`rustroad resize`, CPU `0% GPU`)**: Couples directly to `RustSTA`'s zero-clone `Arc<TimingLib>` engine (`3.04×–3.15×` incremental speedup, `< 30 µs` local legalization) to close SS setup, hold, and max-cap/slew/fanout DRVs across all three PDKs.
- **106k–526k Cell Scale Under 0.55 GiB RAM (CPU `0% GPU`)**: Places **106,161 stdcells + 16 foundry SRAMs (`333,250` placed cells w/ fillers)** in **3.24 s @ 4T** (`540.5 MiB` max peak RSS, bit-exact `1/2/4T`) and assembles **526,080 equivalent cells** (`20×` hardened `25k`-cell `export-lef` blocks + `25.6k` top glue) in **`356.4 MiB` peak RSS**.
- **Mixed-Signal Virtual-Abstract Planning (`PinUse::Analog`, `NetClass`, `rustroad pin-plan`)**: Supports `PinUse::Analog` boundary pins, analog buffer protection (never inserting digital buffers or CTS on analog nets), connectivity-derived multi-domain PDN crossings (`AVDD`/`DVDD`), and deterministic track-aligned pin-slot negotiation (`rustroad pin-plan`) reducing macro boundary HPWL by **28.6%–36.2%** across **IHP SG13G2**, **SKY130A**, and **GF180MCU D** with zero drawn analog polygons (Tier 0 → Tier 1 virtual abstracts).
- **Native Pure-Rust P&R GUI (`rustroad view`), Headless Renderer (`rustroad render`) & GPU Bench (`rustroad bench`)**: Built on `winit 0.30` + `wgpu 30` + `egui 0.37` + `egui_dock 0.22` (`#![deny(unsafe_code)]`, `ControlFlow::Wait` 0% idle CPU/GPU, Signal Forge v2 dark & Paper & Ink light themes) with optional `--no-default-features` headless compilation (zero GUI/GPU deps while keeping Rayon CPU `rustroad render` PNG/SVG intact). Features multi-revision **Stage Timeline Scrubber & Revision Delta** (`rev1..revN` displacement vectors & ECO highlights), lock-free `--watch` live tracking, **7 P&R analysis overlays** (Placement Density, Routing Congestion, IR-Drop & EM via `rustlayout.overlay.v1`, CTS tree & skew histogram, Timing critical paths, Macro dataflow/Pin-Plan flylines, Antenna/PinAccess markers), virtualized 100k+ object browser, bi-directional **`rusteda.focus.v1`** cross-probing (`RustLayout` / `RustSchem` / `RustEDA Studio`), interactive **512-step undo/redo Floorplan/Macro/Blockage/Pin-Slot editor** (`--base-rev` commit & `floorplan.json` export), and non-blocking `BackgroundJobs`. Measured on Apple M6 Metal (`3024×1964`, 600 frames): **P50 `1.40 ms` (`713 FPS`) at 100k cells** and **P50 `1.80 ms` (`556 FPS`) at 526k cells**, **`1.26–1.58 ms`** layer toggles, **`100.00%`** GPU/CPU IoU, and **`6.6–7.3 ms`** CPU rasterization on routed `ihp_picorv32_top` (`16.6k` cells / `188.3k` wires / `147.2k` vias).
- **Unified Suite CLI, Self-Documenting Schemas & `--device auto`**: Exposes global `--device <auto|cpu|gpu|metal|cuda>` (default `auto`, honoring `$RUSTEDA_DEVICE`, guaranteed CPU fallback), `--threads 0`, `--format <text|json>`, case-insensitive `--pdk` aliases, and built-in `rustroad schema <floorplan|physical-config|routing-config|pdn-spec> [--json]` templates.

---

## Verified Same-Host Apple M6 Benchmarks & GPU Participation

All measurements come from same-host Apple M6 (`12` cores, `32 GiB` UMA, `macOS 27.2.1 arm64`) receipts in [Same-Host Multi-Design Report](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) and [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/):

| Benchmark (Same Apple M6 Host, 12T unless noted) | RustROAD / RustEDA | Native M6 Reference (`OpenROAD 26Q4` / `Magic`) | Delta / Verdict | Compute / GPU |
| --- | ---: | ---: | --- | :---: |
| **`ihp_picorv32_top` route+ant / E2E** | **6.09 s** / **15.47 s E2E** | `257.63 s` / `450.64 s E2E` | **42.3× route+ant · 29.1× E2E**, **`+22.7%` SS Fmax**, `0/0/0` DRVs vs `1,807` | **CPU (0% GPU)** |
| **`ihp_sha256_core` route+ant / E2E** | **3.08 s** / **8.83 s E2E** | `114.89 s` / `238.51 s E2E` | **37.4× route+ant · 27.0× E2E**, **`−3.8%` WL**, `0` vs `42` KL ant | **CPU (0% GPU)** |
| **`ihp_aes_core` route+ant / E2E** | **7.51 s** / **19.72 s E2E** | `253.12 s` / `521.67 s E2E` | **33.7× route+ant · 26.5× E2E**, **`+37.9%` SS 1.35V Fmax**, `0` vs `172` ant | **CPU (0% GPU)** |
| **`sky130_sha256_core` route+ant / GDS / E2E** | **5.32 s** / **0.32 s** / **12.14 s** | `76.17 s` / `68.47 s` (Magic) / `264.19 s` | **14.3× route · 217× Magic GDS · 21.8× E2E**, **`+34.8%` SS Fmax**, `0/0/0` DRVs vs `3,040/194` | **CPU (0% GPU)** |
| **Auto `macro-place`** (`2` / `8` / `16` macros) | **17 / 64 / 320 ms** | Hand-placed reference | **−2.0% to −25.5% HPWL**, **+18–20% Fmax**, `0/103` DRC | **CPU (0% GPU)** |
| **In-memory `resize`** (3 PDKs, SS setup+hold+DRV) | **3.04×–3.15×** incr. | Cold reload / baseline | **0 DRVs, 0 overlaps, ABC `&cec` proven** | **CPU (0% GPU)** |
| **Large-scale `ir-drop` PCG** (`250k`-node PDN) | **92.7 ms** (Metal) | `305.9 ms` (12T) / `372.6 ms` (2T) CPU | **3.30× vs 12T · 4.02× vs 2T**, `1.11e-16 V` diff | **Apple M6 Metal GPU** |
| **106k stdcells + 16 SRAMs** (`333k` w/ fillers) | **3.24 s place (4T)** | `≤ 8 GiB` scale gate | **540.5 MiB RSS**, bit-exact `1/2/4T` | **CPU (0% GPU)** |
| **526k eq. cells hierarchical** (`20× 25k` `export-lef`) | **1.16 s top place** | `≤ 8 GiB` scale gate | **356.4 MiB RSS**, `42,466` PDN vias | **CPU (0% GPU)** |
| **P&R GUI `bench`** (`100k` / `526k` cells, `3024×1964`, 600f) | **1.40 ms (`713 FPS`)** / **1.80 ms (`556 FPS`)** | `≤ 4.0 / ≤ 8.3 ms` gate | **`1.26–1.58 ms`** layer toggle, **`100.0%`** GPU/CPU IoU | **Apple M6 Metal GPU** |

---

## Quick Start

```sh
# Build release binary (or via superproject: ./dev build RustROAD --release --timeout 600)
cargo build --release --workspace

# Inspect subcommands and emit ready-to-use JSON config templates
target/release/rustroad --help
target/release/rustroad schema floorplan --json > floorplan.json
target/release/rustroad schema physical-config --json > physical.json
target/release/rustroad schema routing-config --json > routing.json
target/release/rustroad schema pdn-spec --json > pdn.json

# Auto-place hard macros & generate multi-VDD PDN with IR-drop validation (--device auto default)
target/release/rustroad macro-place --tech-lef tech.lef --cell-lef cells.lef \
  --macro-lef sram.lef --netlist mapped.v --floorplan floorplan.json \
  --physical-config physical.json --out-floorplan fp_auto.json --out-physical-config phys_auto.json
target/release/rustroad pdn --spec pdn.json --tech-lef tech.lef --cell-lef cells.lef \
  --floorplan fp_auto.json --def routed.def --power-report power.json \
  --out-pdn pdn_out.json --out-def pdn.def --out-report pdn_report.json

# In-memory setup/hold/DRV resizing + routing + antenna closure
target/release/rustroad --device auto resize --workspace ./ws --base-rev rev3 --phase post-cts \
  --sdc design.sdc --rc-profile rc-nom.json --lib tt=cells_tt.lib --lib ss=cells_ss.lib \
  --repair-drv --repair-setup --repair-hold --format json
target/release/rustroad route --workspace ./ws --base-rev rev4 --config routing.json
target/release/rustroad close-antenna --workspace ./ws --base-rev rev5 --pdk sky130 --routing-config routing.json --format json

# Interactive P&R workbench (GUI enabled by default; build headless with --no-default-features)
target/release/rustroad -w ./ws view --watch --watch-focus .rusteda/focus.json
target/release/rustroad -w ./ws render --rev rev5 --heatmap congestion --theme paper-light --out chip.png --format json
target/release/rustroad bench --synthetic-cells 100000 --synthetic-macros 16 --frames 600 --format json
```

See [RTL-to-GDS Guide](docs/rtl2gds.md), [Architecture](docs/architecture.md), [Routing Convergence](docs/routing-convergence.md), and [Extraction](docs/extraction.md).

## Honest Scope & Known Limits

- **Same-library area & wirelength trade-offs**: On identical `sg13g2_stdcell` and `sky130_fd_sc_hd`, `RustROAD` wins decisively on speed (`14.3×–42.3×` routing, `21.8×–29.1×` E2E), Fmax (`+8.8%` to `+39.0%`), DRV closure (`0/0/0`), and antenna closure (`0`), while native OpenROAD 26Q4 + Yosys currently produces `4.1%–13.9%` smaller non-filler cell area and shorter wirelength on 3 of 4 designs (`RustROAD` achieves `−3.8%` shorter wirelength on `ihp_sha256_core`).
- **OpenROAD PSM IR-drop cell parity**: `rustroad ir-drop` and `rustroad pdn` are verified on analytical and `RustSpice` oracles (`10/10` PDN/EM mutants + `5/5` live CLI mutants); direct cell-by-cell OpenROAD PSM vs. `rustroad ir-drop` comparison remains an active track.
- **Full-SoC detailed routing**: `106k–526k` cell scale is verified through `macro-place`, `pdn`, `import-pdk`, `place`, and `export-lef`; full 100k+ detailed routing & foundry tapeout signoff remain active engineering tracks. See [Development Status](docs/development-status.md).

## License

Apache-2.0 — see [LICENSE](LICENSE).
