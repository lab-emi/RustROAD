<p align="center">
  <img src="docs/assets/rustroad-wordmark.svg" alt="RustROAD" width="360">
</p>

# RustROAD

Physical implementation, implemented in Rust. Place cells, build clock trees, route nets and export GDS.

[Documentation](docs/index.md) · [RustEDA](https://github.com/lab-emi/RustEDA) · [License](LICENSE)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustroad-banner.svg">
  <img src="docs/assets/rustroad-banner.gif" alt="RustROAD workflow for physical implementation" width="1200">
</picture>

## What it does

RustROAD turns a mapped digital netlist into a placed and routed layout. It imports
the technology and cell library, builds a floorplan, places cells, distributes the
clock and routes nets. Intermediate workspaces let you inspect a congestion problem
or isolate an edit before exporting geometry.

## Try it

This workspace needs RustSTA in the same parent directory. Use a recursive [RustEDA
checkout](https://github.com/lab-emi/RustEDA) for matching revisions and enter
`modules/RustROAD`. This command builds the CLI and shows the available inputs
without installing a PDK.

```console
$ cargo run --locked --release --bin rustroad -- schema floorplan --json
```

This prints the floorplan schema as JSON. Find the die bounds and placement area in
the template. Before starting a real design, make sure dimensions use the documented
units and that the core can contain the cells plus routing space.

## Use it with other tools

Use mapped Verilog from RustSys or another synthesizer. Keep the technology LEF,
cell LEF, Liberty and GDS views from one process revision. Exchange placement and
routing through DEF. Feed the routed network to extraction and timing, then compare
the exported GDS with the intended netlist in RustLVS.

## How it is checked

Inspect placement legality, disconnected pins, antenna repairs and routing markers
at their respective stages. Recompute parasitics after changing a route. Compare
timing on the same corners and record which electrical limits were actually
evaluated. When comparing with OpenROAD, record the repair choices made by each
recipe.

See the [Architecture](docs/architecture.md) for details.

## Results

<!-- facts:RustROAD -->
In the December campaign, cell area increased by +3.7% to +13.9% and via counts increased by +9.2% to +79.2%. Wire length changed by −7.0% to +46.7%. The two recipes differed and timing coverage was partial. See the [complete comparison](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/).
<!-- /facts:RustROAD -->

## Limits

Placement can finish on a design that is too congested to route. A placement result
alone says nothing about connectivity or final timing. Native geometry checks cover
a subset of the process rules. Review finalists with independent tools and retain
their diagnostics.

## Acknowledgements

OpenROAD is a separate physical design project and an external reference. The benchmark recipe was prepared for RustEDA.

## Contribute and license

Include a minimal floorplan, affected nets, technology revision and the first stage
where the layout diverges. Sign off contributions with `git commit -s`. See the
[Apache license](LICENSE), [project notice](NOTICE) and [third-party
notices](THIRD_PARTY_NOTICES.md).
