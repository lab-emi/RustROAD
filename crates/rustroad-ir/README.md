# RustROAD IR drop and electromigration

Analyze the retained supply geometry of a placed or routed RustROAD HEAD. A
workspace supplies default source pads from its configured supply ports.

```sh
rustroad ir-drop --workspace ws --net VDD --tech fixtures/pdk/sky130-ir-tech.json \
  --power-rbin power.rbin --power-corner tt --vsrc vsrc.loc \
  --ir-drop-limit-pct 5 --out-overlay ir.json --json
```

The binary power input uses RustSTA's per-instance totals, with the XXH3 footer
verified before decoding. Select a named corner to control which totals are
used. The default chooses the corner closest to `--vdd`, resolving ties by
name. When `--vdd` is omitted, the first corner in name order supplies both
power and nominal voltage. With `--power-json`, pass `--vdd` and an object
mapping instance names to watts. `--uniform-power-w` distributes total design
watts by placed cell area, or evenly over the nodes of a geometry-only mesh.
`--net VSS` computes ground bounce using the same nominal supply voltage to
convert watts to amps.

A `--vsrc` file replaces the default sources. Text files use one
`x_um y_um layer` record per line, with optional `#` comments. Coordinates must
be exactly representable in the design's DBU. JSON accepts an array of pads
or a `rustroad.vsrc.v1` object containing `pads`. Each pad has `at_dbu`,
`layer`, and optional `voltage_v` and `r_pkg_ohm`. The defaults are an ideal
source at the nominal supply voltage on VDD and at zero volts on VSS.

## Standalone mesh

Use `--mesh grid.json` in place of `--workspace` to analyze one named supply
net. Coordinates, widths, and bounding boxes are integers in DBU.

```json
{
  "schema": "rustroad.pdn-mesh.v1",
  "net": "VDD",
  "dbu_per_micron": 1000,
  "segments": [
    { "layer": "met1", "start": [0, 0], "end": [8000, 0], "width_dbu": 500 },
    { "layer": "met2", "start": [0, 0], "end": [0, 8000], "width_dbu": 800 }
  ],
  "vias": [
    { "at_dbu": [0, 0], "lower": "met1", "upper": "met2", "cut": "via", "cuts": 4 }
  ],
  "pads": [
    { "at_dbu": [0, 8000], "layer": "met2", "r_pkg_ohm": 0.05 }
  ],
  "instances": [
    {
      "name": "u0",
      "bbox_dbu": [7500, 0, 8500, 2000],
      "pins": [{ "name": "VPWR", "taps": [{ "layer": "met1", "at_dbu": [8000, 0] }] }]
    }
  ]
}
```

Add `rectangles` as `{layer, bbox_dbu}` for drawn metal. A pin tap can also
specify a contact `bbox_dbu`. Standard cells attach at the closest conductive
rail within their pin geometry. An instance with `is_macro: true` splits its
current over its distinct conductive taps. Vias, pads, rings, and straps
must land on metal. The pre-check reports every source-free component and
unreachable supply pin before any numeric solve.

Collinear runs use the union of their covered intervals and the maximum
width at each interval. Orthogonal joints split at the integer intersection.
Width-only overlaps use access resistors to the intersection. The
lumped sheet model applies the PDK's `corner_squares` factor (default 0.56)
to the half-square at a corner or T, limited by the available segment length.
A via array uses its cut resistance divided by its count. The supplied
PDK files record their resistance and current-limit sources and assumptions.

## Transient input and reporting

`--transient wave.json` uses fixed-step Backward Euler, initialized from the
static operating point. Each pulse adds its total current during the
zero-based half-open step interval `[start_step, end_step)`. Supply an
instance or a `bbox_dbu` region. A region shares current over the instances
whose centers lie in the region, or over the nodes in a geometry-only mesh.

```json
{
  "schema": "rustroad.ir-waveform.v1",
  "dt_ps": 1,
  "steps": 200,
  "pulses": [
    { "instance": "u0", "start_step": 20, "end_step": 120, "current_a": 0.0004 }
  ],
  "decap_f_per_um2": 1.5e-15,
  "C_decap": { "u0": 4.0e-15 }
}
```

Explicit `C_decap` entries override instance capacitance and density. Density
applies to standalone instances marked `is_decap`, and to workspace instances
whose master name contains `decap`. Transient solves reuse one direct
factorization across time steps. `--solver` selects the static solve.
`auto` chooses direct LU up to 50,000 nodes, or for narrow-band systems
within the direct limit. The `klu` option uses RustSpice's adaptive direct
solver and reports the selected numeric backend. PCG verifies a relative
KCL residual of at most `1e-12` and reduces parallel dot products in fixed order.

JSON output puts static voltage metrics under `metrics`. The transient summary
includes the peak time, location, and per-node maxima in canonical order by
layer name, x, and y. EM reports use the maximum absolute branch current
observed over the solve. A disconnected grid exits with a structured error,
null voltage metrics, and open markers in the optional overlay. The threshold
applies to the worst static or transient drop, with metrics and markers retained
when it is exceeded.
