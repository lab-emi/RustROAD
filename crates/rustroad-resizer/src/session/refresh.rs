// SPDX-License-Identifier: Apache-2.0
//! Independent full propagation checkpoints after each eight accepted batches.
use super::*;

const REFRESH: usize = 8;
impl CandidateState {
    /// Each corner owns independent waveform, adjacency and constraint
    /// storage. Retire the large arenas alongside the next analysis.
    pub(super) fn release(self) {
        let Self {
            corners,
            lowered,
            backward,
            live,
            ..
        } = self;
        rayon::join(
            || drop(live),
            || {
                rayon::join(
                    || drop(corners),
                    || {
                        drop(lowered);
                        drop(backward);
                    },
                );
            },
        );
    }
}

impl Timing {
    pub(crate) fn checkpoint(&mut self, rc: &mut RcTable, checks: &Checks) -> Result<()> {
        self.committed += 1;
        if !self.committed.is_multiple_of(REFRESH) {
            return Ok(());
        }
        let (fresh, reference) = self
            .analyze_state(&self.current.netlist, rc, None, None, true)?
            .expect("full refresh");
        verify(&self.current.state, checks, &fresh, &reference)?;
        // Discard the old journal and row storage while constructing
        // the next independent overlay. The reference has already passed
        // every comparison and never reads the outgoing overlay.
        let prior = std::mem::replace(&mut self.current.state, fresh);
        if prior.live.is_some() && rayon::current_num_threads() > 1 {
            rayon::join(|| prior.release(), || self.prepare_patch());
        }
        self.profile.refreshes += 1;
        Ok(())
    }
}

pub(super) fn verify(
    a: &CandidateState,
    checks: &Checks,
    b: &CandidateState,
    reference: &Checks,
) -> Result<()> {
    let mismatch = |field: &str| Error::Invalid(format!("incremental STA mismatch in {field}"));
    if a.keys != b.keys
        || a.corners.len() != b.corners.len()
        || a.backward.len() != b.backward.len()
    {
        return Err(mismatch("identity"));
    }
    let compared: Vec<_> = a
        .corners
        .par_iter()
        .zip(&b.corners)
        .enumerate()
        .map(|(i, (x, y))| {
            let compare = |name: &str, left: &[f64], right: &[f64]| -> Result<()> {
                if left.len() != right.len() {
                    return Err(mismatch(&format!("{name} length")));
                }
                if let Some((j, (p, q))) = left
                    .iter()
                    .zip(right)
                    .enumerate()
                    .find(|(_, (p, q))| p.to_bits() != q.to_bits())
                {
                    return Err(mismatch(&format!(
                        "{} {name}[{j}] {p:?} vs {q:?}",
                        x.corner_name
                    )));
                }
                Ok(())
            };
            compare("slew", &x.node_values.slew, &y.node_values.slew)?;
            compare("arrival", &x.node_values.arr, &y.node_values.arr)?;
            if x.node_values.pred != y.node_values.pred {
                return Err(mismatch("predecessors"));
            }
            if let Some(u) = a.backward.get(i) {
                let v = &b.backward[i];
                compare("endpoint required", &u.endpoint_req, &v.endpoint_req)?;
                compare("required", &u.node_req, &v.node_req)?;
                compare(
                    "pin required",
                    u.pin_required.as_flattened().as_flattened(),
                    v.pin_required.as_flattened().as_flattened(),
                )?;
                compare(
                    "pin slack",
                    u.pin_slack.as_flattened().as_flattened(),
                    v.pin_slack.as_flattened().as_flattened(),
                )?;
            }
            // A sparse table retains its stable row handles. A fresh solve
            // sorts by slack. Compare by pin and rule instead of by row index.
            for kind in DRV_KINDS {
                if x.limits.kind(kind) != y.limits.kind(kind) {
                    return Err(mismatch(&format!(
                        "electrical summary {:?} {:?} vs {:?}",
                        kind,
                        x.limits.kind(kind),
                        y.limits.kind(kind)
                    )));
                }
            }
            let mut index = vec![[None; 3]; a.keys.len()];
            for r in x.limits.rows.iter().filter(|r| r.kind.is_drv()) {
                index[r.node.index()][r.kind.index()] = Some(r);
            }
            for r in y.limits.rows.iter().filter(|r| r.kind.is_drv()) {
                let old = index[r.node.index()][r.kind.index()].take();
                if old.is_none_or(|o| {
                    o != r
                        || [o.limit, o.value, o.slack].map(f64::to_bits)
                            != [r.limit, r.value, r.slack].map(f64::to_bits)
                }) {
                    return Err(mismatch(&format!("electrical row {:?} vs {r:?}", old)));
                }
            }
            if index.iter().flatten().any(Option::is_some) {
                return Err(mismatch("extra electrical row"));
            }
            if x.endpoints.endpoints != y.endpoints.endpoints
                || x.endpoints.records != y.endpoints.records
                || x.endpoints
                    .records
                    .iter()
                    .zip(&y.endpoints.records)
                    .any(|(u, v)| {
                        let bits = |r: &ruststa::engine::prop::SlackRecord| {
                            [r.slack, r.arrival, r.required, r.relation, r.borrowed]
                                .map(f64::to_bits)
                        };
                        bits(u) != bits(v)
                    })
            {
                return Err(mismatch("endpoint records"));
            }
            Ok(())
        })
        .collect();
    // Select the first error in declared corner order.
    for result in compared {
        result?;
    }
    let bits = |c: &CornerMetrics| {
        [
            c.wns_ns,
            Some(c.tns_ns),
            c.worst_setup_slack_ns,
            c.worst_hold_slack_ns,
        ]
        .map(|v| v.map(f64::to_bits))
    };
    if checks.corners != reference.corners
        || !checks
            .corners
            .iter()
            .map(bits)
            .eq(reference.corners.iter().map(bits))
        || checks.drvs != reference.drvs
        || checks.slew_goals != reference.slew_goals
        || checks.setup != reference.setup
        || checks.hold != reference.hold
    {
        return Err(mismatch("resizer checks"));
    }
    Ok(())
}
