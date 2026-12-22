# RustROAD third-party notices

Project code is covered by the [Apache License 2.0](LICENSES/Apache-2.0.txt).
Retain [NOTICE](NOTICE) and all applicable upstream notices with copies.
Dependencies and external inputs keep their own terms.

## RTL and physical data

[The SERV fixture](fixtures/designs/serv.json) contains 18 upstream source
files. Keep [Olof Kindgren's ISC permission](fixtures/designs/rtl/serv/LICENSE)
for 17 files and [Apache-2.0](fixtures/designs/rtl/serv/LICENSE.Apache-2.0)
for the decoder. The [decoder credits](fixtures/designs/rtl/serv/NOTICE.md)
and [RTL inventory](fixtures/designs/rtl/PROVENANCE.md) travel with these files.

The [test input inventory](third-party/pdk-fixtures.csv) lists every synthetic
file under the step tests' PDK input trees. Their bytes reproduce from
[generate.py](crates/rustroad-flow/tests/fixtures/steps/generate.py) and
[generate_pdk_profiles.py](crates/rustroad-flow/tests/fixtures/steps/generate_pdk_profiles.py).
The process names identify the expected formats. Numbers are test data.

Production [profiles](fixtures/pdk) have separate provenance. Match source
hashes and transformations before shipping those tables. The historical
[source-publication record](docs/provenance/source-publication.json)
is a record of a previous publication, with no assurance about unobserved
predecessor files. OpenROAD is an external reference project.

## GUI fonts

The locked [epaint_default_fonts 0.37.0](https://crates.io/crates/epaint_default_fonts/0.37.0)
package provides the GUI fonts. Retain the [original notices](third-party/epaint_default_fonts)
with GUI distributions. Check the [notice hashes](third-party/epaint_default_fonts/SHA256SUMS)
and [font hashes](third-party/epaint_default_fonts/FONT-SHA256SUMS) against
the package when preparing a binary.

| Font | Attribution and terms |
| --- | --- |
| Hack Regular | Source Foundry Authors, 2018. Bitstream, Inc., 2003. [Hack, DejaVu and Bitstream notices](LICENSES/LicenseRef-Hack.txt) |
| Noto Emoji | Copyright 2013 Google Inc. [SIL Open Font License 1.1](LICENSES/OFL-1.1.txt) |
| Ubuntu Light | Copyright 2011 Canonical Ltd. [Ubuntu Font Licence 1.0](LICENSES/Ubuntu-font-1.0.txt) |
| Emoji Icon Font and egui icon subset | Copyright 2014 John Slegers. [MIT license](LICENSES/MIT.txt) and [subset notes](third-party/epaint_default_fonts/egui-icons.txt) |
