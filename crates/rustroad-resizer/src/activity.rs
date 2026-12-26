// SPDX-License-Identifier: Apache-2.0
//! Optional post-synthesis activity. Rates use millionths of a transition
//! per cycle, matching RustSys. Signoff activity is a separate input.
use crate::{Error, Result, model::Model};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use std::{collections::BTreeMap, fmt};

#[derive(Debug)]
pub struct Activity(BTreeMap<String, u64>);

impl<'de> Deserialize<'de> for Activity {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Rates;
        impl<'de> Visitor<'de> for Rates {
            type Value = Activity;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of net names to transitions per cycle")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Activity, M::Error> {
                let mut rates = BTreeMap::new();
                while let Some((name, rate)) = map.next_entry::<String, f64>()? {
                    if name.is_empty()
                        || name.len() > 4096
                        || name.chars().any(|c| c.is_whitespace() || c.is_control())
                    {
                        return Err(M::Error::custom("invalid activity net name"));
                    }
                    if !(0.0..=1_000_000.0).contains(&rate) {
                        return Err(M::Error::custom("expected a finite rate in [0,1000000]"));
                    }
                    if rates
                        .insert(name, (rate * 1_000_000.).round() as u64)
                        .is_some()
                    {
                        return Err(M::Error::custom("duplicate activity net name"));
                    }
                }
                if rates.is_empty() {
                    return Err(M::Error::custom("empty activity map"));
                }
                Ok(Activity(rates))
            }
        }
        d.deserialize_map(Rates)
    }
}

#[derive(Debug, Serialize)]
pub struct ActivityReport {
    pub supplied_names: usize,
    pub matched_names: usize,
    pub annotated_nets: usize,
    pub swaps: usize,
}

impl Activity {
    pub(crate) fn bind(&self, model: &mut Model<'_>) -> Result<ActivityReport> {
        let mut matched = std::collections::BTreeSet::new();
        for (net, id) in model
            .bundle
            .connectivity
            .nets
            .iter()
            .zip(&model.initial_nets)
        {
            let Some(id) = id else { continue };
            for name in std::iter::once(&net.name).chain(&net.aliases) {
                let Some(&rate) = self.0.get(name) else {
                    continue;
                };
                if model
                    .activity
                    .insert(*id, rate)
                    .is_some_and(|prev| prev != rate)
                {
                    return Err(Error::Invalid(format!(
                        "--activity conflicting rates for aliases of {}",
                        net.name
                    )));
                }
                matched.insert(name);
            }
        }
        if matched.is_empty() {
            return Err(Error::Invalid(
                "--activity has no matching digital nets".into(),
            ));
        }
        Ok(ActivityReport {
            supplied_names: self.0.len(),
            matched_names: matched.len(),
            annotated_nets: model.activity.len(),
            swaps: 0,
        })
    }
}
