---
title: RustROAD — Pure-Rust Physical Design, Auto Macro-Place, PDN, Resizer & GDSII
description: Clean-room pure-Rust physical implementation engine (OpenROAD alternative): 12.8x-41.8x faster routing+antenna vs OpenROAD 26Q4, 237x faster GDS vs Magic, powering 21.1x-28.9x same-host Apple M6 E2E (0% GPU), Metal 250k-node IR-drop, and 106k-526k scale.
---

# RustROAD

Clean-room physical implementation in pure Rust with exact `i64` database units: **auto macro placement (`macro-place`)**, **multi-VDD hierarchical PDN (`pdn`)**, **electrostatic placement**, **CTS**, **in-memory timing/DRV resizer (`resize`)**, **12.8×–41.8× faster global/detailed routing + antenna closure vs. native Apple M6 `OpenROAD 26Q4` (`0% GPU`)**, **static/transient IR-drop & EM (`ir-drop`, Metal GPU on `≥ 250k`-node PDNs)**, **metal fill**, **LEF/DEF/GDSII export (`237×` vs Magic)**, **106k–526k cell scale** under `0.55 GiB` RAM, and a **native `wgpu` + `egui_dock` P&R workbench (`rustroad view` / `render` / `bench`)** featuring 7 P&R heatmaps/overlays, Stage Timeline & Revision Delta, interactive Floorplan/Macro editing, and bi-directional `rusteda.focus.v1` cross-probing.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Apple M6 Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) · [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustroad-banner.svg">
  <img src="assets/rustroad-banner.gif" alt="RustROAD pipeline: mapped netlist and LEF inputs through row placement, CTS, detailed routing, RC extraction, and GDSII streamout" width="1200">
</picture>

## Same-Host Apple M6 Highlights (`12T` · 2026-12-22 · CPU vs. Metal GPU Labeled)

| Benchmark (Same Apple M6 Host) | RustROAD / RustEDA | Native M6 `OpenROAD 26Q4` / `Magic` | Delta / Verdict | Compute / GPU |
| --- | ---: | ---: | --- | :---: |
| **`ihp_picorv32_top` route+ant / E2E** | **6.03 s** / **15.30 s E2E** | `252.08 s` / `442.66 s E2E` | **41.8× route · 28.9× E2E**, `+15.3%` SS Fmax, `0/0/0` DRVs vs `1,672/18/1` | **CPU (0% GPU)** |
| **`ihp_sha256_core` route+ant / E2E** | **3.07 s** / **8.69 s E2E** | `120.55 s` / `241.52 s E2E` | **39.3× route · 27.8× E2E**, `−7.0%` WL, `+60.8%` SS Fmax, `0` vs `24` KL ant | **CPU (0% GPU)** |
| **`ihp_aes_core` route+ant / E2E** | **7.25 s** / **18.75 s E2E** | `263.20 s` / `526.56 s E2E` | **36.3× route · 28.1× E2E**, `+29.5%` SS 1.35V Fmax, `0` vs `170` ant | **CPU (0% GPU)** |
| **`sky130_sha256_core` route+ant / GDS / E2E** | **5.57 s** / **0.31 s** / **12.29 s** | `71.48 s` / `73.50 s` (Magic) / `259.21 s` | **12.8× route · 237× Magic GDS · 21.1× E2E**, `+45.7%` Fmax, `0/0/0` DRVs | **CPU (0% GPU)** |
| **Auto `macro-place`** (`2` / `8` / `16` macros) | **17 / 64 / 320 ms** | Hand-placed ref. | **−2.0% to −25.5% HPWL**, **+18–20% Fmax** | **CPU (0% GPU)** |
| **In-memory `resize` + `pdn` + `ir-drop`** | **3.04×–3.15×** incr. | Cold reload / oracles | **0 DRVs**, `5/5` PDN & `10/10` IR mutants | **CPU (0% GPU)** |
| **Metal GPU `ir-drop` PCG** (`250k` nodes) | **Automatic Metal PCG** | 12T / 2T CPU baseline | Auto-engages at `250k` nodes (`1.11e-16 V` parity) | **Apple M6 Metal GPU** |
| **106k flat / 526k hier. scale** (IHP SG13G2) | **3.24 s / 1.16 s place** | `≤ 8 GiB` gate | **540.5 / 356.4 MiB RSS**, bit-exact `1/2/4T` | **CPU (0% GPU)** |
| **P&R GUI `bench`** (`100k` / `526k` cells, `3024×1964`, 600f) | **1.42 ms (`706.2 FPS`)** / **1.81 ms (`553.8 FPS`)** | `≤ 4.0 / ≤ 8.3 ms` gate | Offscreen synthetic bench, **`100.0%`** GPU/CPU IoU | **Apple M6 Metal GPU** |

## Technical Guides

- **Flow**: [RTL-to-GDS](rtl2gds.md) · [Architecture](architecture.md) · [Flow steps](flow-steps.md) · [Signoff](signoff.md)
- **Engines**: [Electrostatic placement](electrostatic-placement.md) · [CTS & routing](cts-routing.md) · [Routing convergence](routing-convergence.md) · [Antenna repair](antenna-groups.md) · [RC extraction](extraction.md) · [GDS export](gds-export.md)
- **Verification**: [Qualification closeout](closeout-2026-10-25.md) · [MPW deviations](mpw-deviations.md) · [Memory budget](memory-budget.md)

## Known Limits

- Native OpenROAD 26Q4 + Yosys currently uses `3.6%–12.2%` less non-filler cell area (`+3.7%` to `+13.9%` in RustEDA) and shorter wirelength on 3 of 4 multi-design cores (`RustROAD` wins wirelength `−7.0%` on `ihp_sha256_core` and wins Fmax, checked SS DRVs, antenna, RSS, and runtime across all four).
- Full 100k+ detailed routing, cell-by-cell OpenROAD PSM IR-drop parity, and foundry tapeout signoff remain active engineering tracks; see [Development status](development-status.md).
