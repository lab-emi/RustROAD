---
title: RustROAD — Pure-Rust Physical Design, Auto Macro-Place, PDN, Resizer & GDSII
description: Clean-room pure-Rust physical implementation engine (OpenROAD alternative): auto macro placement, multi-VDD PDN, electrostatic placement, CTS, in-memory resizer, 2.1–5.2 s full-chip routing powering 102.5–137.3x pure-Rust E2E flows, IR-drop/EM, and 159x faster GDSII export.
---

# RustROAD

Clean-room physical implementation in pure Rust with exact `i64` database units: **auto macro placement (`macro-place`)**, **multi-VDD hierarchical PDN (`pdn`)**, **electrostatic placement**, **CTS**, **in-memory timing/DRV resizer (`resize`)**, **7.8× faster global/detailed routing**, **native antenna closure (`close-antenna`)**, **static/transient IR-drop & EM (`ir-drop`)**, **metal fill**, **LEF/DEF/GDSII export**, and **106k–526k cell scale** under `0.55 GiB` RAM.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustroad-banner.svg">
  <img src="assets/rustroad-banner.gif" alt="RustROAD pipeline: mapped netlist and LEF inputs through row placement, CTS, detailed routing, RC extraction, and GDSII streamout" width="1200">
</picture>

## Highlights

| Benchmark (receipt-backed) | RustROAD / RustEDA | LibreLane / OpenROAD | Delta |
| --- | ---: | ---: | --- |
| **2026-12-07 4-design pure-Rust E2E** (M6 12T vs 4-vCPU Linux ref) | **8.85–18.76 s** (`2.1–5.2 s` route) | `907.7–2,575.4 s` | **102.5×–137.3× E2E** (`89.7–115.2×` @ 4T), **14/14 PASS** |
| **SKY130 `sha256_core` QoR** (identical `sky130_fd_sc_hd`) | **84,739 µm² · 40.32 MHz · 0/0/0 DRVs** | `92,256 µm²` · `33.01 MHz` · `605/68/1` | **−8.1% area**, **+22.1% Fmax**, **0** Magic DRC/Ant |
| **Ibex + 2 SRAMs** (IHP SG13G2, paired 4-vCPU Linux 3-blk) | **219.6 s** | `1,745.5 s` | **7.95× faster**, 9/9 PASS |
| **Ibex + 2 OpenRAMs** (SKY130A, paired 4-vCPU Linux) | **499.6 s** (`631 MiB`) | `1,771.8 s` | **3.55× faster**, 0/0 DRC, 0 DRV |
| **Ibex + 1 SRAM + fill** (GF180MCU D, paired 4-vCPU Linux) | **591.3 s** | `885.6 s` | **1.50× faster**, −3.0% area |
| **Non-Ibex cores** (`picorv32`, `aes`, `sha256` IHP, paired 4-vCPU Linux) | **114–292 s** | `616–1,931 s` | **5.4–8.4× faster**, 3.6–4.8× less RAM |
| **Auto `macro-place`** (`2` / `8` / `16` macros) | **17 / 64 / 320 ms** | Hand-placed ref. | **−2.0% to −25.5% HPWL**, **+18–20% Fmax** |
| **In-memory `resize` + `pdn` + `ir-drop`** | **3.04×–3.15×** incr. | Cold reload / oracles | **0 DRVs**, `5/5` PDN & `10/10` IR mutants |
| **Metal GPU `ir-drop` PCG** (`250k` nodes, M6) | **92.7 ms** (Metal) | `372.6` (2T) / `305.9 ms` (12T) | **4.02× vs 2T · 3.30× vs 12T**, `1.11e-16 V` diff |
| **106k flat / 526k hier. scale** (IHP SG13G2) | **3.24 s / 1.16 s place** | `≤ 8 GiB` gate | **540.5 / 356.4 MiB RSS**, bit-exact `1/2/4T` |
| **Unified CLI & self-documenting schemas** | `rustroad schema <kind>` | `--device auto`, `--threads 0` | **Copy-pasteable JSON templates & guaranteed CPU fallback** |

## Technical Guides

- **Flow**: [RTL-to-GDS](rtl2gds.md) · [Architecture](architecture.md) · [Flow steps](flow-steps.md) · [Signoff](signoff.md)
- **Engines**: [Electrostatic placement](electrostatic-placement.md) · [CTS & routing](cts-routing.md) · [Routing convergence](routing-convergence.md) · [Antenna repair](antenna-groups.md) · [RC extraction](extraction.md) · [GDS export](gds-export.md)
- **Verification**: [Qualification closeout](closeout-2026-10-25.md) · [MPW deviations](mpw-deviations.md) · [Memory budget](memory-budget.md)

## Known Limits

- Direct live OpenROAD PSM IR-drop parity remains `unverified` where `openroad` is absent on host (analytical and `RustSpice` oracles pass).
- Full 100k+ detailed routing and foundry tapeout signoff remain open engineering tracks; see [Development status](development-status.md).
