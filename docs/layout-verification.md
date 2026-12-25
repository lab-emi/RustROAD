# Macro abstracts, metal fill, and layout checks

Add `--json` to any command below for a `rusteda.v1` report. The verification commands exit nonzero when their checks fail. Geometry is in integer database units (DBU). Polygon clips that produce a fractional area report an exact numerator and denominator.

## Macro abstract

```sh
rustroad --workspace ws export-lef --out chip.lef --json
rustroad check-macro-antenna --lef cells.lef --design-lef chip.lef --json
```

The abstract's lower-left corner is its LEF origin. `die_origin_dbu` records the translation from the workspace. Each top-level port keeps its access geometry. Signal ports include connected metal in the local access neighborhood. Supply ports include directly connected access spines. The obstruction rectangles cover the union of wires, patches, supply metal, via geometry, and internal LEF obstructions outside those access shapes. Sidewall areas use the LEF routing layer's `THICKNESS`. The report lists any layers for which the source omits this value.

The antenna check reads supplied cell LEFs or the workspace's imported cell LEF. It also checks the single block in `--design-lef` when supplied. Signal input and bidirectional pins require a gate-area or diffusion-area declaration.

## Floating metal fill

```sh
rustroad metal-fill --input-gds chip.gds \
  --rules fixtures/pdk/gf180-metal-fill-rules.json --output-gds filled.gds \
  --input-def chip.def --macro-lef ram.lef --out-def-fills fills.def \
  --out-filled-def filled.def --json
```

The GF180 profile covers Metal2, Metal3, Metal4, Metal5 and MetalTop. Select the entries used by your stack. The IHP profile covers Metal1 through TopMetal2. The SKY130 profile uses drawing purposes for met1 through met5. With `allow_same_drawing_purpose` enabled, existing drawn geometry remains an obstacle. Separate fill purposes must be empty before insertion. [GF180 dummy-fill rules](https://gf180mcu-pdk.readthedocs.io/en/latest/physical_verification/design_manual/drm_13_3.html), [IHP stream mapping](https://github.com/IHP-GmbH/IHP-Open-PDK/blob/main/ihp-sg13g2/libs.tech/klayout/tech/sg13g2.map), [SKY130 stream mapping](https://github.com/fossi-foundation/open-pdks/blob/main/sky130/magic/sky130gds.tech)

Fill rules express dimensions and phase offsets in the GDS grid or in the file's optional `dbu_per_micron` grid. Layer purposes use `[layer, datatype]` pairs, and adjacent-layer clearances apply to existing drawn geometry. The minimum target is strict. `--below-target emit` writes the available fill and flags layers that miss the target. Phases and optional smaller tiles add to the same set of obstacles. Optional rectangular growth stops at the configured size or target margin. Every emitted DEF tile has positive even height.

The IHP rules also check local Metal2 density on overlapping, die-clipped windows. An underfilled window enables smaller legal tiles even when the global mean is sufficient. The optional `field_fill` rule uses the hierarchical bounding box of the device layers to reserve the entire interior. Uncontacted field diffusion occupies only the outer margin, with the configured device and edge clearances. The report lists this diffusion separately. It is written only to GDS because it has no routing-layer equivalent in DEF or RC extraction.

The die comes from the DEF, the top cell's configured `boundary_layer`, or the top hierarchy's bounding box. Rule entries with `respect_macro_keepout` use the fixed block footprints from DEF and LEF. With GDS alone, `macro_cells` or the block and foreign names in `--macro-lef` identify the referenced cells whose bounding boxes reserve fill space. DEF fills are written as a standalone `FILLS` section in DEF DBU, or GDS DBU if the command receives no DEF. With `--input-def`, `--out-filled-def` also writes a complete copy with that section before the unique `END DESIGN`. The input must have no existing fills. Pass either output to `rustroad extract --fills` to include the floating metal as passive ground geometry. The standalone section uses the design DBU. A full DEF carries its own unit scale.

## Latch-up

```sh
rustroad check-latchup --gds chip.gds --pdk ihp-sg13g2 \
  --top chip --exclude-cell RAM --json
```

The checker certifies continuous Manhattan distance to contacted tie points. LU.a also requires that every validated path stay inside its connected n-well domain. A named exclusion removes that subtree's target and tie shapes while keeping its well geometry. Custom `--rules` can use the format of the [IHP latch-up preset](../fixtures/pdk/ihp-latchup-rules.json). A layer role accepts a single purpose pair or an array of pairs. `--max-distance-dbu` overrides the preset distance. The GF180 and SKY130 presets set distance limits for the contacted-tie coverage check.

## Density

```sh
rustroad check-density --mode utilization --def chip.def --lef cells.lef ram.lef \
  --floorplan floorplan.json --max-percent 65 --json
rustroad check-density --mode gds-window --gds filled.gds --rules density.json \
  --window-dbu 200000 --step-dbu 100000 --json
```

Utilization uses `die_um`, `macro_halo_um`, and `macros` from the floorplan. Each macro entry is keyed by DEF instance name and supplies `cell`, `location_um` and `orientation`. The report includes cell areas and counts by LEF class and divides non-filler standard-cell area by the die area minus the union of clipped macro halos.

GDS window rules use the following shape. `purposes` combines drawing and fill for one layer by union. Use `layer` with a single pair for a one-purpose check. Specify `die_dbu` or `boundary_layer` when the top-level bounding box differs from the die.

```json
{
  "schema": "rustroad.density-rules.v1",
  "die_dbu": [0, 0, 800000, 800000],
  "layers": [
    {"name": "Metal4", "purposes": [[46, 0], [46, 4]], "min_pct": 30, "max_pct": 70}
  ]
}
```

Window and step accept one square dimension or separate x and y dimensions. The CLI flags override `window_dbu` and `step_dbu` in the rules when supplied. The grid includes a full window against the die's far edge. An axis smaller than the window uses the full die span on that axis. Both whole-die density and every generated window must be within the inclusive limits.
