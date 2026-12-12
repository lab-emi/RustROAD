// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 7A exit-gate tests for connectivity-derived multi-domain PDN crossing verification
//! (`AVDD/AVSS` vs `DVDD/DVSS`, missing level-shifter, missing isolation cell, and illegal
//! digital buffering on `USE ANALOG` nets).

#![deny(unsafe_code)]

use std::fs;
use std::path::Path;

use rustroad_ir::IrLimits;
use rustroad_ir::pdn::{PdnRequest, run_pdn};
use serde_json::json;

fn write_base_fixtures(dir: &Path) {
    let tech_lef = "\
VERSION 5.8 ;
UNITS
  DATABASE MICRONS 1000 ;
END UNITS
MANUFACTURINGGRID 0.005 ;
LAYER Metal1
  TYPE ROUTING ;
  DIRECTION HORIZONTAL ;
  PITCH 0.48 ;
  WIDTH 0.16 ;
  SPACING 0.18 ;
END Metal1
LAYER Via1
  TYPE CUT ;
END Via1
LAYER Metal2
  TYPE ROUTING ;
  DIRECTION VERTICAL ;
  PITCH 0.48 ;
  WIDTH 0.20 ;
  SPACING 0.21 ;
END Metal2
LAYER Via2
  TYPE CUT ;
END Via2
LAYER Metal3
  TYPE ROUTING ;
  DIRECTION HORIZONTAL ;
  PITCH 0.48 ;
  WIDTH 0.20 ;
  SPACING 0.21 ;
END Metal3
VIA Via1_std DEFAULT
  LAYER Metal1 ; RECT -0.10 -0.10 0.10 0.10 ;
  LAYER Via1 ;   RECT -0.09 -0.09 0.09 0.09 ;
  LAYER Metal2 ; RECT -0.10 -0.10 0.10 0.10 ;
END Via1_std
VIA Via2_std DEFAULT
  LAYER Metal2 ; RECT -0.10 -0.10 0.10 0.10 ;
  LAYER Via2 ;   RECT -0.09 -0.09 0.09 0.09 ;
  LAYER Metal3 ; RECT -0.10 -0.10 0.10 0.10 ;
END Via2_std
SITE CoreSite
  CLASS CORE ;
  SIZE 0.48 BY 3.78 ;
END CoreSite
END LIBRARY
";
    let cell_lef = "\
VERSION 5.8 ;
UNITS
  DATABASE MICRONS 1000 ;
END UNITS
MACRO BUF_X1
  CLASS CORE ;
  SIZE 1.44 BY 3.78 ;
  PIN A
    DIRECTION INPUT ;
    USE SIGNAL ;
    PORT LAYER Metal1 ; RECT 0.20 0.50 0.40 0.80 ; END
  END A
  PIN Y
    DIRECTION OUTPUT ;
    USE SIGNAL ;
    PORT LAYER Metal1 ; RECT 1.00 0.50 1.20 0.80 ; END
  END Y
  PIN DVDD
    DIRECTION INOUT ;
    USE POWER ;
    PORT LAYER Metal1 ; RECT 0.00 3.50 1.44 3.78 ; END
  END DVDD
  PIN DVSS
    DIRECTION INOUT ;
    USE GROUND ;
    PORT LAYER Metal1 ; RECT 0.00 0.00 1.44 0.28 ; END
  END DVSS
END BUF_X1
MACRO LVL_SHIFT_X1
  CLASS CORE ;
  SIZE 2.40 BY 3.78 ;
  PIN A
    DIRECTION INPUT ;
    USE SIGNAL ;
    PORT LAYER Metal1 ; RECT 0.20 0.50 0.40 0.80 ; END
  END A
  PIN Y
    DIRECTION OUTPUT ;
    USE SIGNAL ;
    PORT LAYER Metal1 ; RECT 2.00 0.50 2.20 0.80 ; END
  END Y
  PIN DVDD
    DIRECTION INOUT ;
    USE POWER ;
    PORT LAYER Metal1 ; RECT 0.00 3.50 2.40 3.78 ; END
  END DVDD
  PIN DVSS
    DIRECTION INOUT ;
    USE GROUND ;
    PORT LAYER Metal1 ; RECT 0.00 0.00 2.40 0.28 ; END
  END DVSS
END LVL_SHIFT_X1
END LIBRARY
";
    let macro_lef = "\
VERSION 5.8 ;
UNITS
  DATABASE MICRONS 1000 ;
END UNITS
MACRO SAR_CMP
  CLASS BLOCK ;
  SIZE 20.0 BY 20.0 ;
  PIN VINP
    DIRECTION INPUT ;
    USE ANALOG ;
    PORT LAYER Metal2 ; RECT 0.0 8.0 0.5 8.4 ; END
  END VINP
  PIN CTRL
    DIRECTION INPUT ;
    USE SIGNAL ;
    PORT LAYER Metal2 ; RECT 19.5 8.0 20.0 8.4 ; END
  END CTRL
  PIN AVDD
    DIRECTION INOUT ;
    USE POWER ;
    PORT LAYER Metal3 ; RECT 0.0 18.0 20.0 19.0 ; END
  END AVDD
  PIN AVSS
    DIRECTION INOUT ;
    USE GROUND ;
    PORT LAYER Metal3 ; RECT 0.0 1.0 20.0 2.0 ; END
  END AVSS
END SAR_CMP
END LIBRARY
";
    let floorplan = json!({
        "name": "mixed_top",
        "units_per_micron": 1000,
        "die_area": { "lx": 0, "ly": 0, "ux": 100000, "uy": 100000 },
        "core_area": { "lx": 10000, "ly": 10000, "ux": 90000, "uy": 90000 },
        "site": { "name": "CoreSite", "width": 480, "height": 3780 },
        "rows": [
            { "x_start": 10000, "x_end": 45000, "y": 10000, "orientation": "N" },
            { "x_start": 10000, "x_end": 45000, "y": 13780, "orientation": "FS" }
        ],
        "macro_placements": {
            "u_cmp": { "x": 60000, "y": 40000, "orientation": "N", "halo": 2000 }
        },
        "macro_ring_halos": []
    });
    fs::write(dir.join("tech.lef"), tech_lef).unwrap();
    fs::write(dir.join("cells.lef"), cell_lef).unwrap();
    fs::write(dir.join("macro.lef"), macro_lef).unwrap();
    fs::write(
        dir.join("floorplan.json"),
        serde_json::to_vec_pretty(&floorplan).unwrap(),
    )
    .unwrap();
}

fn run_case(dir: &Path, avdd_v: f64, def_nets: &str, def_extra_comps: &str) -> Vec<String> {
    let pdn_spec = json!({
        "schema": "rustroad.pdn.v1",
        "domains": [
            {
                "name": "DVDD_DOM",
                "vdd_net": "DVDD",
                "vss_net": "DVSS",
                "nominal_voltage_v": 1.2,
                "region": { "lx": 10000, "ly": 10000, "ux": 48000, "uy": 90000 },
                "level_shifter_cells": ["LVL_SHIFT_*"],
                "isolation_cells": ["ISO_*"]
            },
            {
                "name": "AVDD_DOM",
                "vdd_net": "AVDD",
                "vss_net": "AVSS",
                "nominal_voltage_v": avdd_v,
                "region": { "lx": 55000, "ly": 35000, "ux": 85000, "uy": 65000 },
                "level_shifter_cells": ["LVL_SHIFT_*"],
                "isolation_cells": ["ISO_*"]
            }
        ],
        "rings": [
            { "domain": "DVDD_DOM", "horizontal_layer": "Metal3", "vertical_layer": "Metal2", "width_dbu": 1000, "spacing_dbu": 600, "offset_dbu": 1000 },
            { "domain": "AVDD_DOM", "horizontal_layer": "Metal3", "vertical_layer": "Metal2", "width_dbu": 1000, "spacing_dbu": 600, "offset_dbu": 1000 }
        ],
        "straps": [],
        "macro_rings": []
    });
    fs::write(
        dir.join("pdn.json"),
        serde_json::to_vec_pretty(&pdn_spec).unwrap(),
    )
    .unwrap();

    let def = format!(
        "\
VERSION 5.8 ;
DESIGN mixed_top ;
UNITS DISTANCE MICRONS 1000 ;
DIEAREA ( 0 0 ) ( 100000 100000 ) ;
COMPONENTS 3 ;
  - u_dig BUF_X1 + PLACED ( 12000 10000 ) N ;
  - u_cmp SAR_CMP + FIXED ( 60000 40000 ) N ;
{def_extra_comps}
END COMPONENTS
NETS 2 ;
{def_nets}
END NETS
END DESIGN
"
    );
    fs::write(dir.join("design.def"), def).unwrap();

    let req = PdnRequest {
        spec: dir.join("pdn.json"),
        tech_lef: dir.join("tech.lef"),
        cell_lef: dir.join("cells.lef"),
        macro_lefs: vec![dir.join("macro.lef")],
        floorplan: dir.join("floorplan.json"),
        def: Some(dir.join("design.def")),
        power_report: None,
        out_pdn: None,
        out_def: None,
        out_report: None,
    };
    let report = run_pdn(&req, &IrLimits::default()).expect("run_pdn");
    report
        .domain_crossing_violations
        .into_iter()
        .map(|v| v.code)
        .collect()
}

#[test]
fn connectivity_derived_multi_domain_pdn_catches_all_seeded_faults() {
    let dir = std::env::temp_dir().join(format!(
        "rustroad_ms_pdn_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    write_base_fixtures(&dir);

    // 1. Clean: approved level shifter bridges DVDD (1.2V) -> AVDD (1.8V); analog pin unbuffered.
    let clean = run_case(
        &dir,
        1.8,
        "  - n_ctrl ( u_dig Y ) ( u_ls A ) ( u_cmp CTRL ) ;\n  - n_vin ( PIN VINP ) ( u_cmp VINP ) ;",
        "  - u_ls LVL_SHIFT_X1 + PLACED ( 20000 10000 ) N ;",
    );
    assert!(clean.is_empty(), "clean case must pass, got {clean:?}");

    // 2. Seeded fault: missing level shifter across 1.2V DVDD -> 1.8V AVDD (ZERO manual cross_domain_nets!).
    let no_ls = run_case(
        &dir,
        1.8,
        "  - n_ctrl ( u_dig Y ) ( u_cmp CTRL ) ;\n  - n_vin ( PIN VINP ) ( u_cmp VINP ) ;",
        "",
    );
    assert!(
        no_ls.iter().any(|c| c == "MISSING_LEVEL_SHIFTER"),
        "expected MISSING_LEVEL_SHIFTER, got {no_ls:?}"
    );

    // 3. Seeded fault: missing isolation cell across distinct 1.2V DVDD -> 1.2V AVDD domains.
    let no_iso = run_case(
        &dir,
        1.2,
        "  - n_ctrl ( u_dig Y ) ( u_cmp CTRL ) ;\n  - n_vin ( PIN VINP ) ( u_cmp VINP ) ;",
        "",
    );
    assert!(
        no_iso.iter().any(|c| c == "MISSING_ISOLATION_CELL"),
        "expected MISSING_ISOLATION_CELL, got {no_iso:?}"
    );

    // 4. Seeded fault: illegal digital standard-cell buffer inserted on USE ANALOG net `n_vin`.
    let illegal_buf = run_case(
        &dir,
        1.8,
        "  - n_ctrl ( u_dig Y ) ( u_ls A ) ( u_cmp CTRL ) ;\n  - n_vin ( PIN VINP ) ( u_bad_buf A ) ( u_cmp VINP ) ;",
        "  - u_ls LVL_SHIFT_X1 + PLACED ( 20000 10000 ) N ;\n  - u_bad_buf BUF_X1 + PLACED ( 24000 10000 ) N ;",
    );
    assert!(
        illegal_buf.iter().any(|c| c == "ILLEGAL_ANALOG_BUFFER"),
        "expected ILLEGAL_ANALOG_BUFFER, got {illegal_buf:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
