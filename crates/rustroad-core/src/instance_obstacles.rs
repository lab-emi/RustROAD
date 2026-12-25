//! Shared immutable cell geometry for large routing inputs.
use crate::routing::{Blockage, RouteLimits, budget, invalid};
use crate::{Orientation, Rect, Result, transform_rect};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;
use std::sync::Arc;

const MAX_INSTANCES: usize = crate::MAX_PHYSICAL_INSTANCES;
const MAX_PINS: usize = 256_000_000;
const NO_NET: u32 = u32::MAX;

#[derive(Clone, Debug, Serialize)]
pub struct TemplateObstacle {
    pub layer: u32,
    pub rect: Rect,
    /// A pin ordinal, or None for an obstruction independent of connectivity.
    pub pin: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ObstacleTemplate {
    width: i64,
    height: i64,
    pin_count: u32,
    bounds: Option<Rect>,
    layers: BTreeMap<u32, Vec<(usize, TemplateObstacle)>>,
    #[serde(skip)]
    dense_layers: Vec<Vec<(usize, TemplateObstacle)>>,
    order: Vec<(u32, usize)>,
    shape_count: usize,
}
impl ObstacleTemplate {
    pub fn new(
        width: i64,
        height: i64,
        pin_count: u32,
        shapes: Vec<TemplateObstacle>,
    ) -> Result<Self> {
        if width <= 0 || height <= 0 || shapes.len() > 4_000_000 {
            return Err(budget("cell obstacle template size"));
        }
        let shape_count = shapes.len();
        let mut bounds: Option<Rect> = None;
        let mut layers: BTreeMap<u32, Vec<(usize, TemplateObstacle)>> = BTreeMap::new();
        let mut order = Vec::with_capacity(shape_count);
        for (ordinal, shape) in shapes.into_iter().enumerate() {
            if !shape.rect.valid() || shape.pin.is_some_and(|p| p >= pin_count) {
                return Err(invalid("cell obstacle template geometry/pin"));
            }
            bounds = Some(match bounds {
                None => shape.rect,
                Some(b) => Rect {
                    lx: b.lx.min(shape.rect.lx),
                    ly: b.ly.min(shape.rect.ly),
                    ux: b.ux.max(shape.rect.ux),
                    uy: b.uy.max(shape.rect.uy),
                },
            });
            let layer = layers.entry(shape.layer).or_default();
            order.push((shape.layer, layer.len()));
            layer.push((ordinal, shape));
        }
        let max_dense = layers
            .keys()
            .next_back()
            .copied()
            .filter(|&k| k < 64)
            .map_or(0, |k| k as usize + 1);
        let mut dense_layers = vec![Vec::new(); max_dense];
        for (&layer, shapes) in &layers {
            if (layer as usize) < dense_layers.len() {
                dense_layers[layer as usize] = shapes.clone();
            }
        }
        Ok(Self {
            width,
            height,
            pin_count,
            bounds,
            layers,
            dense_layers,
            shape_count,
            order,
        })
    }

    #[inline]
    fn layer_shapes(&self, layer: u32) -> Option<&[(usize, TemplateObstacle)]> {
        if (layer as usize) < self.dense_layers.len() {
            let slice = &self.dense_layers[layer as usize];
            (!slice.is_empty()).then_some(slice.as_slice())
        } else {
            self.layers.get(&layer).map(Vec::as_slice)
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ObstacleInstance {
    pub template: u32,
    pub pin_start: u32,
    pub at: [i64; 2],
    pub orientation: Orientation,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstanceObstacles {
    templates: Arc<[ObstacleTemplate]>,
    instances: Arc<[ObstacleInstance]>,
    pin_nets: Arc<[u32]>,
    /// Optional logical pin identities for extraction. Routing needs only nets.
    pin_ids: Option<Arc<[u32]>>,
    virtual_shapes: u64,
    layers: BTreeSet<u32>,
}
impl InstanceObstacles {
    pub fn new(
        templates: Vec<ObstacleTemplate>,
        instances: Vec<ObstacleInstance>,
        pin_nets: Vec<u32>,
    ) -> Result<Self> {
        if templates.len() > 65_536 || instances.len() > MAX_INSTANCES || pin_nets.len() > MAX_PINS
        {
            return Err(budget("instanced obstacle table counts"));
        }
        let mut virtual_shapes = 0u64;
        for cell in &instances {
            let master = templates
                .get(cell.template as usize)
                .ok_or_else(|| invalid("obstacle template index"))?;
            if cell.pin_start as usize + master.pin_count as usize > pin_nets.len() {
                return Err(invalid("obstacle pin range"));
            }
            virtual_shapes = virtual_shapes
                .checked_add(master.shape_count as u64)
                .ok_or_else(|| budget("virtual obstacle count"))?;
        }
        let layers = templates
            .iter()
            .flat_map(|t| t.layers.keys().copied())
            .collect();
        Ok(Self {
            templates: templates.into(),
            instances: instances.into(),
            pin_nets: pin_nets.into(),
            pin_ids: None,
            virtual_shapes,
            layers,
        })
    }

    pub fn len(&self) -> usize {
        self.instances.len()
    }
    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }
    pub fn virtual_shapes(&self) -> u64 {
        self.virtual_shapes
    }
    pub fn with_pin_ids(mut self, pins: Vec<u32>) -> Result<Self> {
        if pins.len() != self.pin_nets.len() || pins.iter().any(|&p| p as usize >= MAX_PINS) {
            return Err(invalid("instance logical-pin identity column"));
        }
        self.pin_ids = Some(pins.into());
        Ok(self)
    }
    pub fn has_pin_ids(&self) -> bool {
        self.pin_ids.is_some()
    }
    pub fn shape_count(&self, instance: usize) -> Option<usize> {
        self.instances
            .get(instance)
            .map(|i| self.templates[i.template as usize].shape_count)
    }
    /// One rectangle in original template order, with its global pin identity
    /// when the extraction column is present. No other instance is expanded.
    pub fn shape(&self, instance: usize, ordinal: usize) -> Result<(Blockage, Option<u32>)> {
        let cell = self
            .instances
            .get(instance)
            .ok_or_else(|| invalid("instance shape owner"))?;
        let master = &self.templates[cell.template as usize];
        let &(layer, local) = master
            .order
            .get(ordinal)
            .ok_or_else(|| invalid("instance shape ordinal"))?;
        let shape = &master.layers[&layer][local].1;
        self.placed_shape(cell, master, shape)
    }

    #[inline]
    fn placed_shape(
        &self,
        cell: &ObstacleInstance,
        master: &ObstacleTemplate,
        shape: &TemplateObstacle,
    ) -> Result<(Blockage, Option<u32>)> {
        let pin = shape.pin.map(|p| (cell.pin_start + p) as usize);
        let net = pin.map(|p| self.pin_nets[p]).filter(|&n| n != NO_NET);
        let owner = pin.and_then(|p| self.pin_ids.as_ref().map(|ids| ids[p]));
        let rect = transform_rect(
            shape.rect,
            cell.at[0],
            cell.at[1],
            master.width,
            master.height,
            cell.orientation,
        )?;
        Ok((
            Blockage {
                layer: shape.layer,
                rect,
                net,
            },
            owner,
        ))
    }
    /// Visit one layer with the same ordinals as `shape`. Ordinals remain
    /// stable when another instance queries the shared master template.
    pub fn visit_indexed(
        &self,
        instance: usize,
        layer: u32,
        mut visitor: impl FnMut(usize, Blockage, Option<u32>) -> Result<bool>,
    ) -> Result<bool> {
        let cell = self
            .instances
            .get(instance)
            .ok_or_else(|| invalid("instance shape owner"))?;
        let master = &self.templates[cell.template as usize];
        if let Some(shapes) = master.layer_shapes(layer) {
            for (ordinal, template) in shapes {
                let (shape, pin) = self.placed_shape(cell, master, template)?;
                if !visitor(*ordinal, shape, pin)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    /// Same shape order as `visit_indexed`, but test against an exact local
    /// query before doing world-coordinate transforms. `probe` charges each
    /// comparison, including rejected rectangles.
    pub fn visit_near(
        &self,
        instance: usize,
        layer: u32,
        query: Rect,
        mut probe: impl FnMut() -> Result<()>,
        mut visitor: impl FnMut(usize, Blockage, Option<u32>) -> Result<bool>,
    ) -> Result<bool> {
        if !query.valid() {
            return Err(invalid("invalid instance query rectangle"));
        }
        let cell = self
            .instances
            .get(instance)
            .ok_or_else(|| invalid("instance query owner"))?;
        let master = &self.templates[cell.template as usize];
        let Some(shapes) = master.layer_shapes(layer) else {
            return Ok(true);
        };
        // A reflected axis reverses the query endpoints. Keep the unbounded
        // inverse in i128 even if the world query spans the entire DBU range.
        let inverse = |lo: i64, hi: i64, origin: i64, size: i64, flip: bool| {
            let start = i128::from(origin);
            if flip {
                let end = start + i128::from(size);
                (end - i128::from(hi), end - i128::from(lo))
            } else {
                (i128::from(lo) - start, i128::from(hi) - start)
            }
        };
        let (lx, ux) = inverse(
            query.lx,
            query.ux,
            cell.at[0],
            master.width,
            cell.orientation.is_mirrored_x(),
        );
        let (ly, uy) = inverse(
            query.ly,
            query.uy,
            cell.at[1],
            master.height,
            cell.orientation.is_flipped_y(),
        );
        for &(ordinal, ref shape) in shapes {
            probe()?;
            let r = shape.rect;
            if i128::from(r.lx) < ux
                && lx < i128::from(r.ux)
                && i128::from(r.ly) < uy
                && ly < i128::from(r.uy)
            {
                let (shape, pin) = self.placed_shape(cell, master, shape)?;
                if !visitor(ordinal, shape, pin)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    pub fn heap_bytes(&self) -> u64 {
        let shapes: usize = self
            .templates
            .iter()
            .flat_map(|t| t.layers.values())
            .map(|v| v.capacity() * size_of::<(usize, TemplateObstacle)>())
            .sum();
        (self.instances.len() * size_of::<ObstacleInstance>()
            + self.pin_nets.len() * 4
            + self.pin_ids.as_ref().map_or(0, |v| v.len() * 4)
            + shapes
            + self
                .templates
                .iter()
                .map(|t| t.order.capacity() * size_of::<(u32, usize)>())
                .sum::<usize>()
            + self.templates.len() * 4096) as u64
    }
    pub(crate) fn validate(&self, layer_count: usize, limits: &RouteLimits) -> Result<()> {
        let count: usize = self
            .templates
            .iter()
            .flat_map(|t| t.layers.values())
            .map(Vec::len)
            .sum();
        if count > limits.max_obstacles
            || self
                .templates
                .iter()
                .any(|t| t.layers.keys().any(|&l| l as usize >= layer_count))
        {
            return Err(budget("instanced obstacle geometry budget/layer"));
        }
        Ok(())
    }
    pub(crate) fn has_layer(&self, layer: u32) -> bool {
        self.layers.contains(&layer)
    }
    pub(crate) fn layer_count(&self) -> usize {
        self.layers.len()
    }
    pub(crate) fn instance_layers(&self, instance: usize) -> impl Iterator<Item = u32> + '_ {
        self.templates[self.instances[instance].template as usize]
            .layers
            .keys()
            .copied()
    }
    pub(crate) fn bounds(&self, index: usize) -> Result<Option<Rect>> {
        let cell = self.instances[index];
        let t = &self.templates[cell.template as usize];
        t.bounds
            .map(|b| {
                transform_rect(
                    b,
                    cell.at[0],
                    cell.at[1],
                    t.width,
                    t.height,
                    cell.orientation,
                )
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexed_shapes_keep_pin_identity_and_transformed_integer_geometry() {
        let source = InstanceObstacles::new(
            vec![
                ObstacleTemplate::new(
                    4,
                    6,
                    1,
                    vec![
                        TemplateObstacle {
                            layer: 0,
                            rect: Rect {
                                lx: 1,
                                ly: 1,
                                ux: 3,
                                uy: 2,
                            },
                            pin: Some(0),
                        },
                        TemplateObstacle {
                            layer: 2,
                            rect: Rect {
                                lx: 0,
                                ly: 3,
                                ux: 4,
                                uy: 4,
                            },
                            pin: None,
                        },
                    ],
                )
                .unwrap(),
            ],
            vec![
                ObstacleInstance {
                    template: 0,
                    pin_start: 0,
                    at: [-10, -20],
                    orientation: Orientation::N,
                },
                ObstacleInstance {
                    template: 0,
                    pin_start: 1,
                    at: [20, 30],
                    orientation: Orientation::FS,
                },
            ],
            vec![3, 8],
        )
        .unwrap();
        assert!(!source.has_pin_ids());
        assert!(source.clone().with_pin_ids(vec![99]).is_err());
        let source = source.with_pin_ids(vec![99, 102]).unwrap();
        assert_eq!(source.shape_count(0), Some(2));
        assert_eq!(source.shape_count(2), None);
        let (normal, owner) = source.shape(0, 0).unwrap();
        assert_eq!(
            normal.rect,
            Rect {
                lx: -9,
                ly: -19,
                ux: -7,
                uy: -18
            }
        );
        assert_eq!((normal.net, owner), (Some(3), Some(99)));
        let (flipped, owner) = source.shape(1, 0).unwrap();
        assert_eq!(
            flipped.rect,
            Rect {
                lx: 21,
                ly: 34,
                ux: 23,
                uy: 35
            }
        );
        assert_eq!((flipped.net, owner), (Some(8), Some(102)));
        let (obstruction, owner) = source.shape(1, 1).unwrap();
        assert_eq!(
            obstruction.rect,
            Rect {
                lx: 20,
                ly: 32,
                ux: 24,
                uy: 33
            }
        );
        assert_eq!((obstruction.net, owner), (None, None));
        assert!(source.shape(1, 2).is_err());
        assert!(source.shape(2, 0).is_err());
        for instance in 0..2 {
            for layer in [0, 2] {
                for query in [
                    Rect {
                        lx: -10,
                        ly: -20,
                        ux: -6,
                        uy: -17,
                    },
                    Rect {
                        lx: 20,
                        ly: 33,
                        ux: 24,
                        uy: 36,
                    },
                    Rect {
                        lx: 100,
                        ly: 100,
                        ux: 102,
                        uy: 102,
                    },
                ] {
                    let mut expected = Vec::new();
                    for ordinal in 0..source.shape_count(instance).unwrap() {
                        let (shape, owner) = source.shape(instance, ordinal).unwrap();
                        let r = shape.rect;
                        if shape.layer == layer
                            && r.lx < query.ux
                            && query.lx < r.ux
                            && r.ly < query.uy
                            && query.ly < r.uy
                        {
                            expected.push((ordinal, r, shape.net, owner));
                        }
                    }
                    let mut actual = Vec::new();
                    let mut work = 0;
                    source
                        .visit_near(
                            instance,
                            layer,
                            query,
                            || {
                                work += 1;
                                Ok(())
                            },
                            |i, shape, owner| {
                                actual.push((i, shape.rect, shape.net, owner));
                                Ok(true)
                            },
                        )
                        .unwrap();
                    assert_eq!(actual, expected);
                    assert_eq!(work, 1);
                }
            }
        }
    }
}

#[cfg(test)]
mod orientation_tests {
    use super::*;

    fn rect(lx: i64, ly: i64, ux: i64, uy: i64) -> Rect {
        Rect { lx, ly, ux, uy }
    }

    #[test]
    fn asymmetric_sky130_a21oi_a2_and_transform_bounds() {
        // sky130_fd_sc_hd__a21oi_1 A2 li1, 1000 DBU/um.
        let pin = rect(1445, 995, 1740, 1325);
        for (i, (token, expected)) in [
            ("N", rect(1445, 995, 1740, 1325)),
            ("FS", rect(1445, 1395, 1740, 1725)),
            ("FN", rect(100, 995, 395, 1325)),
            ("S", rect(100, 1395, 395, 1725)),
        ]
        .into_iter()
        .enumerate()
        {
            let o = Orientation::parse_def(token).unwrap();
            assert_eq!(o.index(), i);
            assert_eq!(o.as_def_str(), token);
            assert_eq!(o.with_mirrored_x(true), Orientation::ALL[i | 2]);
            assert_eq!(o.with_mirrored_x(false), Orientation::ALL[i & 1]);
            assert_eq!(transform_rect(pin, 0, 0, 1840, 2720, o).unwrap(), expected);
        }
        assert!(Orientation::parse_def("FE").is_none());
        assert!(transform_rect(pin, 0, 0, 0, 1, Orientation::N).is_err());
        assert!(transform_rect(pin, 0, 0, 1, -1, Orientation::N).is_err());
        assert!(transform_rect(rect(3, 0, 1, 2), 0, 0, 1, 1, Orientation::N).is_err());
        assert!(transform_rect(pin, i64::MAX, 0, 1840, 2720, Orientation::FN).is_err());
        assert!(transform_rect(rect(8, 0, 10, 2), i64::MAX - 2, 0, 10, 2, Orientation::S).is_ok());
    }

    #[test]
    fn visit_near_matches_brute_force_for_both_reflections() {
        assert!(ObstacleTemplate::new(0, 7, 0, vec![]).is_err());
        assert!(ObstacleTemplate::new(11, 0, 0, vec![]).is_err());
        let template = ObstacleTemplate::new(
            11,
            7,
            1,
            vec![
                TemplateObstacle {
                    layer: 0,
                    rect: rect(1, 2, 4, 3),
                    pin: Some(0),
                },
                TemplateObstacle {
                    layer: 0,
                    rect: rect(5, -1, 12, 2),
                    pin: None,
                },
                TemplateObstacle {
                    layer: 66,
                    rect: rect(0, 5, 2, 7),
                    pin: Some(0),
                },
            ],
        )
        .unwrap();
        let cells = Orientation::ALL
            .into_iter()
            .map(|orientation| ObstacleInstance {
                template: 0,
                pin_start: 0,
                at: [-7, 13],
                orientation,
            })
            .collect();
        let source = InstanceObstacles::new(vec![template], cells, vec![42])
            .unwrap()
            .with_pin_ids(vec![8])
            .unwrap();
        for instance in 0..4 {
            for layer in [0, 66, 2] {
                for query in (-10..8)
                    .flat_map(|x| (10..24).map(move |y| rect(x, y, x + 1, y + 1)))
                    .chain([
                        rect(i64::MIN, i64::MIN, i64::MAX, i64::MAX),
                        rect(i64::MAX - 1, 12, i64::MAX, 20),
                    ])
                {
                    let mut expected = Vec::new();
                    for i in 0..source.shape_count(instance).unwrap() {
                        let (s, p) = source.shape(instance, i).unwrap();
                        let r = s.rect;
                        if s.layer == layer
                            && r.lx < query.ux
                            && query.lx < r.ux
                            && r.ly < query.uy
                            && query.ly < r.uy
                        {
                            expected.push((i, r, s.net, p));
                        }
                    }
                    let mut actual = Vec::new();
                    source
                        .visit_near(
                            instance,
                            layer,
                            query,
                            || Ok(()),
                            |i, s, p| {
                                actual.push((i, s.rect, s.net, p));
                                Ok(true)
                            },
                        )
                        .unwrap();
                    assert_eq!(actual, expected, "{instance} {layer} {query:?}");
                }
            }
        }
    }
}
