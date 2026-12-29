//! What the size valve drops of a clustered tile stays counted (#992): a
//! dropped point's `point_count` and aggregates go to one the tile keeps.

use super::*;
use crate::mvt::{PropertyRef, PropertyValue, TileProjector};
use crate::overview::cluster::{AccumulateOp, AggState};

/// What `--cluster` says of each point, by published name.
#[derive(Debug)]
pub(super) struct ClusterColumns {
    pub(super) count: String,
    /// The count and the category counts too, as sums.
    pub(super) aggregates: Vec<(String, AccumulateOp)>,
    /// The input rows that are no points, though a coarse level may draw one
    /// for them. Ascending.
    pub(super) shapes: Vec<u64>,
}

impl ClusterColumns {
    /// Of the file `reader`; `None` if it has no clusters.
    pub(super) fn of(
        (reader, band): (&OverviewFile, BandRead<'_>),
        published: &PublishedNames,
    ) -> Result<Option<Self>, ExportError> {
        let made = reader.meta().generalization.as_ref();
        let clustering = made.and_then(|g| Some((g, g.clustering.as_ref()?)));
        let Some((made, clustering)) = clustering.filter(|(_, c)| c.enabled) else {
            return Ok(None);
        };
        let name = |column: &str| published.publish(column).to_string();
        let count = name(&clustering.point_count_column);
        let categories = clustering.categories.iter();
        let categories = categories.flat_map(|c| c.values.iter().map(|v| c.count_column(v)));
        let accumulated = clustering.accumulated.iter();
        let aggregates = std::iter::once((count.clone(), AccumulateOp::Sum))
            .chain(accumulated.filter_map(|a| Some((name(&a.column), AccumulateOp::parse(&a.op)?))))
            .chain(categories.map(|c| (name(&c), AccumulateOp::Sum)))
            .collect();
        let mut bands = made.representation.iter().flatten();
        let as_points =
            made.collapse.as_deref() == Some("point") || bands.any(|b| b.repr == "point");
        let shapes = match as_points {
            true => shapes(reader, band)?,
            false => Vec::new(),
        };
        Ok(Some(Self {
            count,
            aggregates,
            shapes,
        }))
    }
}

/// The input rows the finest level draws as no point.
fn shapes(reader: &OverviewFile, band: BandRead<'_>) -> Result<Vec<u64>, ExportError> {
    let finest = reader.num_levels() - 1;
    let mut rows = Vec::new();
    read_overview(
        band,
        finest,
        &reader.row_groups(finest, None),
        Some(&[]),
        ReadPass::Scan,
        BAND_READ_AHEAD_BATCHES,
        |batch, _| {
            let packed = batch.column(batch.num_columns() - 1).as_binary::<i32>();
            let drawn = file::input_rows(&batch).iter().zip(packed);
            rows.extend(drawn.filter_map(|(&row, bytes)| {
                (!crate::world::is_packed_point(bytes?)).then_some(row)
            }));
            Ok(ReadFlow::Continue)
        },
    )?;
    Ok(rows)
}

/// A clustered point that lies in the tile itself, not in its buffer: the one
/// tile of its zoom that answers for its count.
struct Counted<'a> {
    layer: u16,
    seq: u64,
    at: (f64, f64),
    props: &'a SharedProps,
    columns: &'a ClusterColumns,
}

/// The counted points of a tile before the valve; none without `--cluster`.
#[derive(Default)]
pub(super) struct Carry<'a> {
    /// By layer and `seq`.
    points: Vec<Counted<'a>>,
    /// Of each layer, the point that is never dropped: the best ranked.
    held: Vec<(u16, u64)>,
}

impl<'a> Carry<'a> {
    pub(super) fn of(
        members: impl Iterator<Item = &'a Member>,
        tb: &TileBounds,
        opts: &TileEncoding<'a>,
    ) -> Self {
        let layers = || opts.layers.iter().map(|l| &l.counted);
        if opts.counted.is_none() && layers().all(Option::is_none) {
            return Self::default();
        }
        let project = TileProjector::new(tb, opts.extent);
        let edge = f64::from(opts.extent);
        // A point that rounds onto the far edge is the next tile's, unless the
        // buffer is too narrow for that one to draw it.
        let rounded = buffer_fraction(opts) * f64::from(opts.extent) >= 0.5;
        let inside = |p: &geo::Point<f64>| {
            let (x, y) = match rounded {
                true => {
                    let (x, y) = project.round(p.x(), p.y());
                    (f64::from(x), f64::from(y))
                }
                false => project.project(p.x(), p.y()),
            };
            [x, y].iter().all(|v| (0.0..edge).contains(v))
        };
        let mut best: BTreeMap<u16, (u64, u64)> = BTreeMap::new();
        let mut points = Vec::new();
        for m in members {
            let (columns, base) = match opts.layers.get(usize::from(m.layer)) {
                Some(layer) => match &layer.counted {
                    Some((columns, base)) => (&**columns, *base),
                    None => continue,
                },
                None => match opts.counted {
                    Some(columns) => (columns, 0),
                    None => continue,
                },
            };
            let at = match &m.geom {
                Geometry::Point(p) => Some(p).filter(|p| inside(p)),
                Geometry::MultiPoint(points) => points.0.iter().find(|p| inside(p)),
                _ => None,
            };
            let Some(at) = at.filter(|_| {
                let row = m.seq.checked_sub(base);
                row.is_some_and(|row| columns.shapes.binary_search(&row).is_err())
            }) else {
                continue;
            };
            let held = best.entry(m.layer).or_insert((m.rank, m.seq));
            *held = (*held).min((m.rank, m.seq));
            points.push(Counted {
                layer: m.layer,
                seq: m.seq,
                at: at.x_y(),
                props: &m.props,
                columns,
            });
        }
        points.sort_unstable_by_key(|p| (p.layer, p.seq));
        Self {
            points,
            held: best.iter().map(|(&l, &(_, seq))| (l, seq)).collect(),
        }
    }

    fn holds<M: TileFeature>(&self, m: &M) -> bool {
        !self.held.is_empty() && self.held.contains(&(m.layer(), m.source_row()))
    }

    /// `kept` of `members`, in their order, with those that must stay.
    pub(super) fn with_held<'m>(
        &self,
        members: &'m [Member],
        kept: Vec<&'m Member>,
    ) -> Vec<&'m Member> {
        if self.held.is_empty() {
            return kept;
        }
        let mut kept = kept.into_iter().peekable();
        let mut stays = |m: &Member| kept.next_if(|k| std::ptr::eq(*k, m)).is_some();
        let members = members.iter();
        members.filter(|m| stays(m) || self.holds(*m)).collect()
    }

    /// Put first in `order`, places in `members` by [`order_to_drop`], what
    /// must stay, and with `lone` what was first. How many those are.
    pub(super) fn hold<M: TileFeature>(
        &self,
        members: &[M],
        order: &mut [usize],
        lone: bool,
    ) -> usize {
        if self.held.is_empty() {
            return usize::from(lone);
        }
        let first = order.first().copied().filter(|_| lone);
        let stays = |i: usize| Some(i) == first || self.holds(&members[i]);
        order.sort_by_key(|&i| !stays(i));
        order.partition_point(|&i| stays(i))
    }

    /// `kept`, each point with what the dropped ones nearest to it said.
    /// `None` if no counted point is missing.
    ///
    /// Nearest is of the kept points before and after it in input order,
    /// which is spatial order.
    pub(super) fn carried<'m, M: TileFeature>(&self, kept: &'m [M]) -> Option<Vec<Carried<'m, M>>> {
        if self.points.is_empty() {
            return None;
        }
        // Per counted point, its place in `kept`.
        let mut places: Vec<Option<usize>> = vec![None; self.points.len()];
        for (i, m) in kept.iter().enumerate() {
            let key = (m.layer(), m.source_row());
            if let Ok(p) = (self.points).binary_search_by_key(&key, |p| (p.layer, p.seq)) {
                places[p] = Some(i);
            }
        }
        if places.iter().all(Option::is_some) {
            return None;
        }
        let same_layer = |a: usize, b: &usize| self.points[a].layer == self.points[*b].layer;
        let mut after: Vec<Option<usize>> = vec![None; places.len()];
        let mut next = None;
        for p in (0..places.len()).rev() {
            next = if places[p].is_some() { Some(p) } else { next };
            after[p] = next.filter(|n| same_layer(p, n));
        }
        // Which point goes to which.
        let mut moves: Vec<(usize, usize)> = Vec::new();
        let mut before: Option<usize> = None;
        for p in 0..places.len() {
            if places[p].is_some() {
                before = Some(p);
                continue;
            }
            let away = |to: &usize| {
                let ((x, y), (tx, ty)) = (self.points[p].at, self.points[*to].at);
                (x - tx) * (x - tx) + (y - ty) * (y - ty)
            };
            let sides = before.filter(|b| same_layer(p, b)).into_iter();
            let sides = sides.chain(after[p]);
            if let Some(to) = sides.min_by(|a, b| away(a).total_cmp(&away(b))) {
                moves.push((to, p));
            }
        }
        moves.sort_by_key(|&(to, _)| to);
        let groups: Vec<&[(usize, usize)]> = moves.chunk_by(|a, b| a.0 == b.0).collect();
        let sums = crate::owner_map::owner_map(&groups, |group| {
            let to = group[0].0;
            let from = group.iter().map(|&(_, p)| &self.points[p]);
            (places[to], self.points[to].joined(from))
        });
        let mut out: Vec<_> = kept
            .iter()
            .map(|member| Carried {
                member,
                props: None,
            })
            .collect();
        for (place, props) in sums {
            if let Some(place) = place {
                out[place].props = Some(props);
            }
        }
        Some(out)
    }
}

impl Counted<'_> {
    /// Its properties, for it and `others`.
    fn joined<'p>(&'p self, others: impl Iterator<Item = &'p Self>) -> SharedProps {
        let columns = self.columns;
        let mut totals: Vec<Total> = Vec::new();
        totals.resize_with(columns.aggregates.len(), Total::default);
        for p in std::iter::once(self).chain(others) {
            // shortcut: a mean's weight counts nulls too, and is 1 where
            // `point_count` is not published; exact needs a count per column.
            let count = p.props.iter().find(|(name, _)| *name == columns.count);
            let weight = count.and_then(|(_, v)| number(v)?.1);
            let weight = weight.map_or(1, |n| u64::try_from(n).unwrap_or(1));
            for (name, value) in p.props.iter() {
                let at = columns.aggregates.iter().position(|(n, _)| n == name);
                if let Some(at) = at {
                    totals[at].add(value, columns.aggregates[at].1, weight);
                }
            }
        }
        let names = columns.aggregates.iter().zip(totals);
        let values: Vec<(&str, PropertyValue)> = names
            .filter_map(|((name, op), total)| Some((name.as_str(), total.finish(*op)?)))
            .collect();
        self.props.with_values(&values)
    }
}

/// A number, and as an integer if it is one. A `--string-property` is text.
fn number(value: PropertyRef<'_>) -> Option<(f64, Option<i128>)> {
    let whole = |n: i128| Some((n as f64, Some(n)));
    match value {
        PropertyRef::Int(n) => whole(n.into()),
        PropertyRef::UInt(n) => whole(n.into()),
        PropertyRef::Float(v) => Some((v.into(), None)),
        PropertyRef::Double(v) => Some((v, None)),
        PropertyRef::String(s) => match s.parse::<i128>() {
            Ok(n) => whole(n),
            Err(_) => Some((s.parse().ok()?, None)),
        },
        PropertyRef::Bool(_) => None,
    }
}

/// One aggregate being joined.
#[derive(Default)]
struct Total {
    /// The first value, whose type the result has.
    like: Option<PropertyValue>,
    /// Exact, while every value is an integer.
    whole: Option<i128>,
    state: Option<AggState>,
}

impl Total {
    fn add(&mut self, value: PropertyRef<'_>, op: AccumulateOp, weight: u64) {
        let Some((v, whole)) = number(value) else {
            return;
        };
        self.whole = match (&self.like, self.whole, whole) {
            (None, _, first) => first,
            (Some(_), Some(a), Some(b)) => match op {
                AccumulateOp::Max => Some(a.max(b)),
                AccumulateOp::Min => Some(a.min(b)),
                _ => a.checked_add(b),
            },
            _ => None,
        };
        let state = self.state.get_or_insert_with(AggState::new);
        match op {
            AccumulateOp::Mean => state.add_mean(v, weight),
            _ => state.add(v),
        }
        self.like.get_or_insert_with(|| value.to_owned());
    }

    fn finish(self, op: AccumulateOp) -> Option<PropertyValue> {
        let v = self.state?.finalize(op)?;
        let whole = self.whole.filter(|_| op != AccumulateOp::Mean);
        let integer = whole.unwrap_or_else(|| v.round() as i128);
        // A sum past 64 bits is written rounded, not cut off.
        let wide = |_| PropertyValue::Double(v);
        Some(match self.like? {
            PropertyValue::Int(_) => i64::try_from(integer).map_or_else(wide, PropertyValue::Int),
            PropertyValue::UInt(_) => u64::try_from(integer).map_or_else(wide, PropertyValue::UInt),
            PropertyValue::Float(_) => PropertyValue::Float(v as f32),
            PropertyValue::Double(_) => PropertyValue::Double(v),
            PropertyValue::String(_) => PropertyValue::String(match whole {
                Some(n) => n.to_string(),
                None => {
                    let v: arrow_array::ArrayRef =
                        Arc::new(arrow_array::Float64Array::from(vec![v]));
                    as_text(&v).ok()?.as_string::<i32>().value(0).to_string()
                }
            }),
            PropertyValue::Bool(_) => return None,
        })
    }
}

/// A kept feature, with the properties it has for the dropped ones.
pub(super) struct Carried<'m, M> {
    pub(super) member: &'m M,
    props: Option<SharedProps>,
}

impl<M: TileFeature> TileFeature for Carried<'_, M> {
    fn layer(&self) -> u16 {
        self.member.layer()
    }
    fn own_geometry(&self) -> &Geometry<f64> {
        self.member.own_geometry()
    }
    fn size(&self) -> f64 {
        self.member.size()
    }
    fn coords_count(&self) -> usize {
        self.member.coords_count()
    }
    fn encode(
        &self,
        tb: &TileBounds,
        extent: u32,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> crate::mvt::EncodedFeatureGeometry {
        self.member.encode(tb, extent, diagnostics)
    }
    fn properties(&self) -> &SharedProps {
        self.props
            .as_ref()
            .unwrap_or_else(|| self.member.properties())
    }
    fn feature_id(&self) -> Option<u64> {
        self.member.feature_id()
    }
    fn source_row(&self) -> u64 {
        self.member.source_row()
    }
    fn rank(&self) -> u64 {
        self.member.rank()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(op: AccumulateOp, values: &[(PropertyValue, u64)]) -> Option<PropertyValue> {
        let mut total = Total::default();
        for (value, weight) in values {
            total.add(value.as_ref(), op, *weight);
        }
        total.finish(op)
    }

    /// Integers stay exact past 2^53, and a sum past 64 bits is not cut off.
    #[test]
    fn integers_join_exactly() {
        use PropertyValue::{Double, Int, String, UInt};
        let big = (1i64 << 60) + 1;
        let of = |op, values: [PropertyValue; 2]| total(op, &values.map(|v| (v, 1)));
        assert_eq!(
            of(AccumulateOp::Sum, [Int(big), Int(2)]),
            Some(Int(big + 2))
        );
        assert_eq!(
            of(AccumulateOp::Max, [Int(big), Int(big - 1)]),
            Some(Int(big))
        );
        assert_eq!(
            of(AccumulateOp::Min, [Int(big), Int(big - 1)]),
            Some(Int(big - 1))
        );
        let max = [Int(i64::MAX), Int(1)];
        assert_eq!(of(AccumulateOp::Sum, max), Some(Double(2f64.powi(63))));
        let max = [UInt(u64::MAX), UInt(1)];
        assert_eq!(of(AccumulateOp::Sum, max), Some(Double(2f64.powi(64))));
        let text = [String("7".into()), String("5".into())];
        assert_eq!(of(AccumulateOp::Sum, text), Some(String("12".into())));
    }

    /// A mean has the weight of the points it is of.
    #[test]
    fn means_join_by_count() {
        use PropertyValue::{Double, Int};
        let mean = |values: &[_]| total(AccumulateOp::Mean, values);
        assert_eq!(
            mean(&[(Double(1.0), 3), (Double(5.0), 1)]),
            Some(Double(2.0))
        );
        assert_eq!(mean(&[(Int(1), 1), (Int(4), 1)]), Some(Int(3)));
        assert_eq!(mean(&[]), None);
    }
}
