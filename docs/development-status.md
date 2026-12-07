# Development status

Updated **2026-12-07**. All published RustROAD benchmark numbers are measured strictly on **Apple M6** (`12` logical cores, `32 GiB` UMA, `macOS 27.2.1 arm64`, pinned LLVM `rustc 1.100.0`) against official unmodified native Apple Silicon `arm64` **OpenROAD 26Q4** (`Bazel -c opt`, commit `c4d317e`, `12` threads, exact LibreLane 3.0.17 PDK configuration). Earlier 4-vCPU Linux Xeon / Ibex host campaign snapshots have been retired so all published metrics reflect a single fair same-host comparison.

## Same-Host Apple M6 Status · 2026-12-07

- **Routing & antenna closure (`14.3×–42.3×` faster, `100% CPU / 0% GPU`)**: Across all four multi-design chips (`ihp_sha256_core`, `ihp_picorv32_top`, `ihp_aes_core`, `sky130_sha256_core`), `RustROAD` detailed routing + antenna closure finishes in **`3.08–7.51 s`** vs **`76.17–257.63 s`** in native OpenROAD 26Q4 on the exact same Apple M6 host — with **`0` external KLayout/Magic antenna violations** (vs `42` on `ihp_sha256_core`, `172` on `ihp_aes_core`, and `110` on `sky130_sha256_core` in native OpenROAD).
- **Floorplan + Place + CTS + Resize (`1.15×–1.44×` faster, `100% CPU / 0% GPU`)**: Runs in **`1.89–3.47 s`** vs **`2.36–4.00 s`** in native OpenROAD, closing **`0/0/0` slew/cap/fanout DRVs** on `ihp_sha256_core`, `ihp_picorv32_top`, and `sky130_sha256_core` (vs `1,807` slew DRVs on `ihp_picorv32_top` and `3,040` slew + `194` cap DRVs on `sky130_sha256_core` in native OpenROAD) and **`+8.8%` to `+39.0%` higher Fmax** (measured by independent `OpenSTA 3.2.0`).
- **GDSII export (`3.4×–217.4×` faster, `100% CPU / 0% GPU`)**: Direct pure-Rust GDSII streamout runs in **`0.24–0.35 s`** vs `0.83–1.19 s` (KLayout IHP) and **`68.47 s`** (Magic SKY130A = **`217.4×` faster**).
- **Honest QoR trade-off**: Native OpenROAD + Yosys currently produces **`4.1%–13.9%` smaller non-filler cell area** across the 4 chips and shorter wirelength on 3 of 4 chips (`RustROAD` wins wirelength by **`−3.8%`** on `ihp_sha256_core`, `583.9` vs `606.8 mm`).
- **Explicit GPU disclosure**: All four full-chip E2E RTL-to-GDS runs execute **100% on CPU (`0% GPU`)** under both `--device auto` and `--device cpu` (verified by bit-identical GDSII and SPEF SHA-256 hashes). For large **≥ 250k-node PDN meshes**, `rustroad ir-drop --device auto` automatically engages the **Apple M6 Metal GPU** CSR-PCG solver (**`92.7 ms`** vs `305.9 ms` 12T CPU = **`3.30×` vs 12T / `4.02×` vs 2T**, `1.11e-16 V` parity).

| Design (PDK) | Compute / GPU | Route + Antenna (RustROAD vs OpenROAD) | GDS Export (RustROAD vs KL/Magic) | Fmax TT/SS (`OpenSTA 3.2.0`) | External DRC / Ant (RustEDA) |
| --- | --- | ---: | ---: | --- | :---: |
| **`ihp_picorv32_top`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **6.09 s** vs `257.63 s` (**42.3×**) | **0.30 s** vs `1.00 s` (**3.4×**) | **`+37.3%` TT / `+22.7%` SS** (`0/0/0` DRVs vs `1,807`) | **0 / 0** |
| **`ihp_sha256_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **3.08 s** vs `114.89 s` (**37.4×**) | **0.24 s** vs `0.83 s` (**3.4×**) | **`+8.8%` TT/SS 1.35V** (`−3.8%` WL, `0/0/0` DRVs) | **0 / 0** |
| **`ihp_aes_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **7.51 s** vs `253.12 s` (**33.7×**) | **0.35 s** vs `1.19 s` (**3.4×**) | **`+39.0%` TT / `+37.9%` SS 1.35V** | **0 / 0** |
| **`sky130_sha256_core`** (`sky130A`) | **CPU (0% GPU)** | **5.32 s** vs `76.17 s` (**14.3×**) | **0.32 s** vs `68.47 s` (**217.4×**) | **`+33.4%` TT / `+34.8%` SS** (`0/0/0` DRVs vs `3,040/194`) | **0 / 0** |
| **250k-node PDN `ir-drop` CSR-PCG** | **Apple M6 Metal GPU** | — | — | **`92.7 ms`** vs `305.9 ms` 12T CPU (**`3.30×` vs 12T / `4.02×` vs 2T**) | `1.11e-16 V` parity |

[Apple M6 Multi-Design Receipt](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) ·
[Whole-Flow Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) ·
[RustEDA Engine Status](https://lab-emi.github.io/RustEDA/engine-status/)

## Architecture & Native Flow Integration

- **Zero-Python native flow**: All physical design stages (`init`, `floorplan`, `place`, `cts`, `resize`, `route`, `close-antenna`, `extract`, `ir-drop`, `export-gds`, `export-def`) run directly as pure-Rust binaries orchestrated by `rusteda flow run` with zero Python subprocesses.
- **In-process `RustRCX` & `RustSTA`**: Post-route parasitic extraction (`rustrcx-core` strip extraction + streamed IEEE 1481 SPEF) and incremental timing/resizing (`Arc<TimingLib>`) run in-process without file round-trips.
- **Three Open PDKs**: Verified end-to-end across **IHP SG13G2**, **SKY130A**, and **GF180MCU D** with strict integer-DBU geometry, deterministic multi-thread output, and unified `--device auto` / `--threads 0` CLI flags.

See [Native Flow Steps](flow-steps.md), [Routing Budget](routing-budget.md), and [Extraction](extraction.md).
