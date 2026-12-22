# Development status

Updated **2026-12-22**. All published RustROAD benchmark numbers are measured strictly on **Apple M6** (`12` logical cores, `32 GiB` UMA, `macOS 27.3 arm64`, pinned LLVM `rustc 1.100.0`) against official unmodified native Apple Silicon `arm64` **OpenROAD 26Q4** (`Bazel -c opt`, `12` threads, matched PDK/SDC/corner configuration). Earlier 4-vCPU Linux Xeon / Ibex host campaign snapshots have been retired so all published metrics reflect a single fair same-host comparison.

## Same-Host Apple M6 Status · 2026-12-22

- **Routing & antenna closure (`12.8×–41.8×` faster, `100% CPU / 0% GPU`)**: Across all four multi-design chips (`ihp_sha256_core`, `ihp_picorv32_top`, `ihp_aes_core`, `sky130_sha256_core`), `RustROAD` detailed routing + antenna closure finishes in **`3.07–7.25 s`** vs **`71.48–263.20 s`** in native OpenROAD 26Q4 on the exact same Apple M6 host — with **`0` external KLayout/Magic antenna violations** (vs `24` on `ihp_sha256_core`, `170` on `ihp_aes_core`, and `125` on `sky130_sha256_core` in native OpenROAD).
- **Floorplan + Place + CTS + Resize (`1.17×–1.49×` faster, `100% CPU / 0% GPU`)**: Runs in **`1.86–3.36 s`** vs **`2.77–3.94 s`** in native OpenROAD, closing **`0/0/0` slew/cap/fanout DRVs** on all four chips at matched SS/TT/FF corners (vs `14/42/1` on `ihp_sha256_core`, `1,672/18/1` on `ihp_picorv32_top`, `107/124/4` on `ihp_aes_core`, and `2,945/243/0` on `sky130_sha256_core` in native OpenROAD) and **`+15.3%` to `+60.8%` higher SS Fmax** (measured by independent `OpenSTA 3.2.0`).
- **GDSII export (`3.1×–237.1×` faster, `100% CPU / 0% GPU`)**: Direct pure-Rust GDSII streamout runs in **`0.23–0.35 s`** vs `0.82–1.18 s` (KLayout IHP) and **`73.50 s`** (Magic SKY130A = **`237.1×` faster**).
- **Honest QoR trade-off**: Native OpenROAD + Yosys currently uses **`3.6%–12.2%` less non-filler cell area** (`+3.7%` to `+13.9%` in RustEDA) across the 4 chips and shorter wirelength on 3 of 4 chips (`RustROAD` wins wirelength by **`−7.0%`** on `ihp_sha256_core`, `583.9` vs `628.0 mm`).
- **Explicit GPU disclosure**: All four full-chip E2E RTL-to-GDS runs execute **100% on CPU (`0% GPU`)** under both `--device auto` and `--device cpu` (verified per step and by bit-identical GDSII and SPEF SHA-256 hashes). For large **≥ 250k-node PDN meshes**, `rustroad ir-drop --device auto` automatically engages the **Apple M6 Metal GPU** CSR-PCG solver (`1.11e-16 V` parity).

| Design (PDK) | Compute / GPU | Route + Antenna (RustROAD vs OpenROAD) | GDS Export (RustROAD vs KL/Magic) | Fmax TT/SS (`OpenSTA 3.2.0`) | External DRC / Ant (RustEDA) |
| --- | --- | ---: | ---: | --- | :---: |
| **`ihp_picorv32_top`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **6.03 s** vs `252.08 s` (**41.8×**) | **0.31 s** vs `0.97 s` (**3.1×**) | **`+12.0%` TT / `+15.3%` SS** (`0/0/0` DRVs vs `1,672/18/1`) | **0 / 0** |
| **`ihp_sha256_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **3.07 s** vs `120.55 s` (**39.3×**) | **0.23 s** vs `0.82 s` (**3.6×**) | **`+55.1%` TT / `+60.8%` SS 1.35V** (`−7.0%` WL, `0/0/0` DRVs) | **0 / 0** |
| **`ihp_aes_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **7.25 s** vs `263.20 s` (**36.3×**) | **0.35 s** vs `1.18 s` (**3.4×**) | **`+22.9%` TT / `+29.5%` SS 1.35V** (`0/0/0` DRVs) | **0 / 0** |
| **`sky130_sha256_core`** (`sky130A`) | **CPU (0% GPU)** | **5.57 s** vs `71.48 s` (**12.8×**) | **0.31 s** vs `73.50 s` (**237.1×**) | **`+45.8%` TT / `+45.7%` SS** (`0/0/0` DRVs vs `2,945/243/0`) | **0 / 0** |
| **250k-node PDN `ir-drop` CSR-PCG** | **Apple M6 Metal GPU** | — | — | Automatic Metal CSR-PCG engages at `250k` nodes | `1.11e-16 V` parity |

[Apple M6 Multi-Design Receipt](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) ·
[Whole-Flow Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) ·
[RustEDA Engine Status](https://lab-emi.github.io/RustEDA/engine-status/)

## Architecture & Native Flow Integration

- **Zero-Python native flow**: All physical design stages (`init`, `floorplan`, `place`, `cts`, `resize`, `route`, `close-antenna`, `extract`, `ir-drop`, `export-gds`, `export-def`) run directly as pure-Rust binaries orchestrated by `rusteda flow run` with zero Python subprocesses.
- **In-process `RustRCX` & `RustSTA`**: Post-route parasitic extraction (`rustrcx-core` strip extraction + streamed IEEE 1481 SPEF) and incremental timing/resizing (`Arc<TimingLib>`) run in-process without file round-trips.
- **Three Open PDKs**: Verified end-to-end across **IHP SG13G2**, **SKY130A**, and **GF180MCU D** with strict integer-DBU geometry, deterministic multi-thread output, and unified `--device auto` / `--threads 0` CLI flags.

See [Native Flow Steps](flow-steps.md), [Routing Budget](routing-budget.md), and [Extraction](extraction.md).
