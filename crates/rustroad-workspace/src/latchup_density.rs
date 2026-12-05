// SPDX-License-Identifier: Apache-2.0
//! Placed-cell utilization, GDS window density, and contacted-tie coverage.
#![deny(unsafe_code)]

mod coverage;
mod density;

pub use coverage::{LatchupPdk, LatchupReport, LatchupRequest, check_latchup};
pub use density::{
    DensityReport, DensityRequest, UtilizationReport, UtilizationRequest, check_density,
    check_utilization,
};
