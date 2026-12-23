#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Reproduce the two-buffer power fixture with the RustEDA and RustSTA CLIs."""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import tempfile


TESTS = Path(__file__).resolve().parents[1] / "crates/rustroad-cli/tests"
LIB_SHA256 = "99c30113c23bd7d1fd8a608e870f88e6873da82e399e7f4062d3b95e76122a53"
POWER_SHA256 = "35a913245f856142c4e764bf609b6f2abb3677dbbe752b96799d953eed64cbb6"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("liberty", type=Path, help="RustSTA verification/fixtures/synthetic/power/tiny.lib")
    lib = parser.parse_args().liberty.resolve(strict=True)
    if hashlib.sha256(lib.read_bytes()).hexdigest() != LIB_SHA256:
        raise SystemExit("Unexpected synthetic library")
    verilog = re.findall(r'const NETLIST: &str = r"([^"]+)";', (TESTS / "ir_drop.rs").read_text())
    if len(verilog) != 1:
        raise SystemExit("Expected one test netlist")
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        (root / "pdn_cells.v").write_text(verilog[0])
        (root / "test.sdc").write_text("create_clock -period 20 [get_ports a]\nset_load 0.02 [get_ports y]\n")
        for cmd in [
            ["rusteda", "init", "-w", "ws"],
            ["rusteda", "import", "-w", "ws", "--base-rev", "rev0", "--lib", lib,
             "--corner", "tt", "--netlist", "pdn_cells.v", "--sdc", "test.sdc"],
            ["ruststa", "power", "-w", "ws", "--rev", "rev1", "--corner", "tt", "--out-rbin", "power.rbin"],
        ]:
            subprocess.run(cmd, check=True, cwd=root, stdout=subprocess.DEVNULL, timeout=60)
        result = (root / "power.rbin").read_bytes()
        if (result != (TESTS / "fixtures/ir-power.rbin").read_bytes()
                or hashlib.sha256(result).hexdigest() != POWER_SHA256):
            raise SystemExit("Power table mismatch")
    print("Matched ir-power.rbin", POWER_SHA256)


if __name__ == "__main__":
    main()
