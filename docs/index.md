---
title: RustROAD
description: "Place cells, build clock trees, route nets and export GDS."
---

# RustROAD

Place cells, build clock trees, route nets and export GDS. Inspect congestion and unconnected nets. Review antenna and timing after routing.

## Scope

In the December four-design campaign, cell area increased by 3.7% to 13.9% and via counts increased by 9.2% to 79.2% relative to our OpenROAD-based recipe. Wire length ranged from 7.0% shorter to 46.7% longer. The recipe omitted post-route repairs and margins. One design failed strict equivalence and electrical coverage was partial.

## Read the guides

- [Architecture](architecture.md)
- [Development status](development-status.md)
- [RTL to GDS](rtl2gds.md)

## Acknowledgments

OpenROAD is a separate physical design project and an external reference. The benchmark recipe was prepared for RustEDA.
