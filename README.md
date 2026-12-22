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

## Scope

<!-- facts:RustROAD -->
In the December campaign, cell area increased by +3.7% to +13.9% and via counts increased by +9.2% to +79.2%. Wire length changed by −7.0% to +46.7%. The two recipes differed and timing coverage was partial. See the [complete comparison](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/).
<!-- /facts:RustROAD -->

Inspect congestion and unconnected nets. Review antenna and timing after routing.

## Quick start

Build the command-line tool from a recursive checkout and inspect its
supported options before selecting a backend or process.

```sh
cargo build --locked --release --bin rustroad
target/release/rustroad --help
```

## Documentation

- [Architecture](docs/architecture.md)
- [Development status](docs/development-status.md)
- [RTL to GDS](docs/rtl2gds.md)

## Acknowledgments

OpenROAD is a separate physical design project and an external reference. The benchmark recipe was prepared for RustEDA.

## License

See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
