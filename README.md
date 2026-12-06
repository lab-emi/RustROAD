<p align="center">
  <img src="docs/assets/rustroad-wordmark.svg" alt="RustROAD — Place, CTS, route &amp; GDSII" width="360">
</p>

<p align="center">
  <strong>Clean-room, pure-Rust physical implementation engine: auto macro placement, multi-VDD PDN, placement, CTS, in-memory resizer, routing, antenna closure, IR-drop/EM, metal fill, and DBU-exact GDSII/LEF.</strong><br>
  7.8× faster routing · 159× faster GDS/DEF/LEF export · 106k flat / 526k hierarchical scale in ≤ 0.53 GiB RAM · Bit-exact across threads<br><br>
  <a href="https://lab-emi.github.io/RustEDA/modules/rustroad/">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="https://lab-emi.github.io/RustEDA/benchmarks/">Benchmarks</a> ·
  <a href="docs/development-status.md">Development Status</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustroad-banner.svg">
  <img src="docs/assets/rustroad-banner.gif" alt="RustROAD pipeline: mapped netlist and LEF inputs through row placement, CTS, detailed routing, RC extraction, and GDSII streamout" width="1200">
</picture>

## Why RustROAD?

In legacy open-source RTL-to-GDS flows (**OpenROAD** + **LibreLane**), physical routing and GDS/LEF streamout account for **over 84% of total flow runtime** (`2,083 s` routing + `266 s` Magic/KLayout export on Ibex SG13G2). **RustROAD** rebuilds the entire physical back end from scratch in **pure Rust with exact `i64` integer database units (DBU)** across **IHP SG13G2**, **SKY130A**, and **GF180MCU D**:

- **7.8× Faster Routing & 159× Faster Streamout**: Cuts Ibex SG13G2 global+detailed routing from **2,083.4 s → 266.7 s** (`−7.7%` wirelength, `−1.3%` vias) and GDS/DEF/netlist export from **266.3 s → 1.67 s**, powering **3.55×–8.39× faster** paired end-to-end RTL-to-GDS runs across four open-source cores.
- **Auto Macro Placement (`rustroad macro-place`)**: Multi-level flat-CSR dataflow clustering + deterministic `SplitMix64` mixed-size SA + peripheral/IO affinity + exact-DBU legalization, automatic `cut-rows`, and halos — beating hand-placed references by **−2.0% to −25.5% HPWL** and **+18.0% to +19.9% Fmax** across 2/8/16-macro benchmarks with `0/103` live `RustDRC`.
- **Multi-VDD Hierarchical PDN (`rustroad pdn`) & Metal GPU IR-Drop/EM Solver (`rustroad ir-drop`)**: Declarative `rustroad.pdn.v1` single-VDD & dual-VDD (`VDD_CORE`/`VDD_AON` + `LVLSHIFT`/`ISO`) grid generation with built-in static/transient IR-drop and electromigration solving consuming multi-corner `RustSTA` VCD power reports (`5/5` live CLI mutants + `10/10` PDN/EM fault mutants caught, `rustlayout.overlay.v1` heatmap export). On Apple M6, mixed-precision Metal CSR-PCG with exact `f64` defect correction & ill-conditioned fallback solves a **250k-node PDN in `92.7 ms`** (**4.02×** vs 2T / **3.30×** vs 12T CPU) to **`1.11e-16 V`** (1 ULP) agreement with CPU `f64`.
- **In-Memory Physical Resizer (`rustroad resize`)**: Couples directly to `RustSTA`'s zero-clone `Arc<TimingLib>` engine (`3.04×–3.15×` incremental speedup, `< 30 µs` local legalization) to close SS setup, hold, and max-cap/slew/fanout DRVs across all three PDKs (ABC `&cec` proven).
- **106k–526k Cell Scale Under 0.55 GiB RAM**: Places **106,161 stdcells + 16 foundry SRAMs (`333,250` placed cells w/ fillers)** in **3.24 s @ 4T** (`540.5 MiB` max peak RSS, bit-exact `1/2/4T`) and assembles **526,080 equivalent cells** (`20×` hardened `25k`-cell `export-lef` blocks + `25.6k` top glue) in **`356.4 MiB` peak RSS** (`15×` under the 8 GiB gate).
- **Unified Suite CLI, Self-Documenting Schemas & `--device auto`**: Exposes global `--device <auto|cpu|gpu|metal|cuda>` (default `auto`, honoring `$RUSTEDA_DEVICE`, with guaranteed CPU fallback when Metal/CUDA is absent), `--threads 0` (all logical CPUs), `--format <text|json>`, case-insensitive `--pdk` aliases, built-in `rustroad schema <floorplan|physical-config|routing-config|pdn-spec> [--json]` templates, and actionable `NO_ROUTE` diagnostics naming exact blocking instances/pins/nets.
- **Native Signoff Helpers**: Built-in `close-antenna` (SKY130A `2 → 0` Magic-verified, `0` DRC), `export-lef`, `metal-fill`, `check-latchup`, `check-density`, `check-macro-antenna`, and parallel 2.5D RC extraction (`RustRCX`).

---

## Verified Benchmarks & Scale Receipts

Full receipts live in [Ibex Three-PDK](https://lab-emi.github.io/RustEDA/benchmarks/ibex-three-pdk/), [Multi-Design](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/), [Tight-Clock Fmax](https://lab-emi.github.io/RustEDA/benchmarks/tight-clock-fmax/), and [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/):

| Benchmark (receipt-backed) | RustROAD / RustEDA | Reference (`OpenROAD` / `LibreLane`) | Delta / Verdict |
| --- | ---: | ---: | --- |
| **Ibex + 2 SRAMs** (IHP SG13G2, 3-blk to GDS) | **219.6 s** | `1,745.5 s` | **7.95× faster**, 9/9 PASS |
| **Ibex + 2 OpenRAMs** (SKY130A, clean single binary) | **499.6 s** (`631 MiB`) | `1,771.8 s` (`~2.2 GiB`) | **3.55× faster**, 0/0 DRC, 0 DRV |
| **Ibex + 1 SRAM + fill** (GF180MCU D, 3-blk) | **591.3 s** | `885.6 s` | **1.50× faster**, −3.0% area |
| **Non-Ibex cores** (`picorv32`, `aes`, `sha256` IHP) | **114–292 s** | `616–1,931 s` | **5.4–8.4× faster**, 3.6–4.8× less RAM |
| **Detailed + global routing** (Ibex SG13G2 in-flow) | **266.7 s** | `2,083.4 s` | **7.8× faster**, −7.7% WL, −1.3% vias |
| **Auto `macro-place`** (`2` / `8` / `16` macros) | **17 / 64 / 320 ms** | Hand-placed reference | **−2.0% to −25.5% HPWL**, **+18–20% Fmax** |
| **In-memory `resize`** (3 PDKs, SS setup+hold+DRV) | **3.04×–3.15×** incr. | Cold reload / baseline | **0 DRVs, 0 overlaps, ABC `&cec` proven** |
| **Metal GPU `ir-drop` PCG** (250k-node PDN, M6) | **92.7 ms** (Metal) | `372.6 ms` (2T) / `305.9 ms` (12T) | **4.02× vs 2T · 3.30× vs 12T**, `1.11e-16 V` diff |
| **106k stdcells + 16 SRAMs** (`333k` w/ fillers) | **3.24 s place (4T)** | `≤ 8 GiB` scale gate | **540.5 MiB RSS**, bit-exact `1/2/4T` |
| **526k eq. cells hierarchical** (`20× 25k` `export-lef`) | **1.16 s top place** | `≤ 8 GiB` scale gate | **356.4 MiB RSS**, `42,466` PDN vias |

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
```

See [RTL-to-GDS Guide](docs/rtl2gds.md), [Architecture](docs/architecture.md), [Routing Convergence](docs/routing-convergence.md), and [Extraction](docs/extraction.md).

## Honest Scope & Known Limits

- **OpenROAD PSM IR-drop parity**: `rustroad ir-drop` and `rustroad pdn` are verified on analytical and `RustSpice` oracles (`10/10` PDN/EM mutants + `5/5` live CLI mutants); direct live parity against OpenROAD's PSM engine remains `unverified` on macOS hosts where OpenROAD is absent.
- **Standalone 2-thread extraction**: Legacy strip extraction in `RustROAD` (`0.85×` OpenRCX at 4T, `1.52×` slower at 2T) is being superseded by `RustRCX`'s track-sweepline engine (`41.2 ms` on 53k wires at 4T).
- **Full-SoC detailed routing**: 106k–526k cell scale is verified through `macro-place`, `pdn`, `import-pdk`, `place`, and `export-lef`; full 100k+ detailed routing & foundry tapeout signoff remain active engineering tracks. See [Development Status](docs/development-status.md).

## License

Apache-2.0 — see [LICENSE](LICENSE).
