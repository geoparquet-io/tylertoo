//! Tile members as the stores hold them (#922): runs of fixed-size records
//! over one byte buffer.
use super::*;

/// The members one chunk of a read gave one partition, in row order. A
/// feature's properties are stored once a run, and so is its geometry where
/// several tiles hold it whole (#815).
///
/// PERF (#922): a member was a 120-byte struct with two heap buffers of its
/// own, in vectors that grew by doubling. A run is three exact allocations.
#[derive(Debug)]
pub(super) struct Run {
    pub(super) names: PropertyNames,
    grid: Grid,
    /// [`Member::layer`] of each member.
    pub(super) layer: u16,
    /// Added to each member's `seq`: a joined layer's place after the ones before.
    seq_base: u64,
    records: Box<[Record]>,
    /// Each member's `--feature-id`, or empty.
    ids: Box<[u64]>,
    /// The packed property rows and geometries.
    bytes: Box<[u8]>,
    /// What the budgets charge the run ([`Record::price`]).
    pub(super) price: usize,
}

#[derive(Clone, Copy, Debug)]
struct Record {
    key: u64,
    seq: u64,
    bbox: GapBox,
    props: Span,
    /// A packed geometry, or a point's two coordinates ([`Span::POINT`]).
    geom: Span,
}

/// What a budget charges a member beside its property row and geometry: what
/// it held before runs, so that the caps they set admit the same members.
pub(super) const MEMBER_PRICE: usize = 120;

impl Record {
    fn price(&self) -> usize {
        let geom = match self.geom.len {
            Span::POINT => 0,
            len => 16 + len as usize,
        };
        MEMBER_PRICE + self.props.len as usize + geom
    }
}

/// `len` bytes of a run's buffer from `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    at: u32,
    len: u32,
}

impl Span {
    /// The length that says a point's `x` and `y` are there. No packed geometry
    /// is this long: a run's buffer is shorter.
    const POINT: u32 = u32::MAX;

    fn range(self) -> std::ops::Range<usize> {
        let len = if self.len == Self::POINT {
            16
        } else {
            self.len
        };
        self.at as usize..self.at as usize + len as usize
    }
}

/// The bytes a run's buffer may hold, so that a [`Span`] reaches them all.
const MAX_RUN_BYTES: usize = u32::MAX as usize - 1;

/// The bytes a run's buffer, and its records, close it at, unless one member is
/// larger.
///
/// PERF (#922): mimalloc puts blocks past 10 KiB in pages of 512 KiB and more,
/// which held runs of a dozen tiles. NZ parcels and Mato Grosso under
/// `bounded` kept 0.2 GB of freed runs until the last of those tiles encoded.
const RUN_BYTES: usize = 8 << 10;

/// Smallest spilled run: its header, with no members.
pub(super) const RUN_WIRE_MIN: usize = 40;

const RECORD_WIRE: usize = 48;

impl Run {
    pub(super) fn len(&self) -> usize {
        self.records.len()
    }

    /// Where the run's bytes are, and how many.
    #[cfg(test)]
    pub(super) fn buffer(&self) -> (*const u8, usize) {
        (self.bytes.as_ptr(), self.bytes.len())
    }

    /// The tile of the first member; the run's others lie in its partition.
    pub(super) fn first_key(&self) -> Option<u64> {
        self.records.first().map(|r| r.key)
    }

    fn geometry(&self, record: &Record) -> Result<Geometry<f64>, ExportError> {
        let bytes = &self.bytes[record.geom.range()];
        if record.geom.len == Span::POINT {
            let at = |i: usize| f64::from_le_bytes(bytes[i..i + 8].try_into().expect("8 bytes"));
            return Ok(geo::Point::new(at(0), at(8)).into());
        }
        // Packed by this process, so only a spill read can spoil it.
        self.grid.unpack(bytes).map_err(|_| spill_corrupt())
    }

    /// The bytes [`Self::write`] appends.
    pub(super) fn wire_len(&self) -> usize {
        RUN_WIRE_MIN + RECORD_WIRE * self.records.len() + 8 * self.ids.len() + self.bytes.len()
    }

    /// Append the run to a spill segment. Floats spill as bit patterns.
    pub(super) fn write(&self, buf: &mut Vec<u8>, names: &SpillNames) {
        put_u32(buf, names.id(&self.names));
        put_u32(buf, u32::from(self.grid.exponent()));
        put_u32(buf, u32::from(self.layer));
        put_u32(buf, u32::from(!self.ids.is_empty()));
        put_u64(buf, self.seq_base);
        put_u64(buf, self.records.len() as u64);
        put_u64(buf, self.bytes.len() as u64);
        for r in &self.records {
            put_u64(buf, r.key);
            put_u64(buf, r.seq);
            for v in r.bbox.words() {
                put_u32(buf, v as u32);
            }
            for v in [r.props.at, r.props.len, r.geom.at, r.geom.len] {
                put_u32(buf, v);
            }
        }
        for &id in &self.ids {
            put_u64(buf, id);
        }
        buf.extend_from_slice(&self.bytes);
    }

    pub(super) fn read(cur: &mut SpillCursor<'_>, names: &SpillNames) -> Result<Self, ExportError> {
        let corrupt = spill_corrupt;
        let names = names.tables.get(cur.u32()? as usize).ok_or_else(corrupt)?;
        let grid = u8::try_from(cur.u32()?).ok().and_then(Grid::from_exponent);
        let grid = grid.ok_or_else(corrupt)?;
        let layer = u16::try_from(cur.u32()?).map_err(|_| corrupt())?;
        let has_ids = match cur.u32()? {
            0 => false,
            1 => true,
            _ => return Err(corrupt()),
        };
        let seq_base = cur.u64()?;
        let (n, len) = (cur.u64()?, cur.u64()?);
        // Never trust a count for an allocation.
        if cur.bounded(n, RECORD_WIRE) as u64 != n {
            return Err(corrupt());
        }
        let records: Box<[Record]> = (0..n)
            .map(|_| {
                Ok(Record {
                    key: cur.u64()?,
                    seq: cur.u64()?,
                    bbox: GapBox::from_words(
                        [cur.u32()?, cur.u32()?, cur.u32()?, cur.u32()?].map(|v| v as i32),
                    ),
                    props: Span {
                        at: cur.u32()?,
                        len: cur.u32()?,
                    },
                    geom: Span {
                        at: cur.u32()?,
                        len: cur.u32()?,
                    },
                })
            })
            .collect::<Result<_, ExportError>>()?;
        let ids = if has_ids { n } else { 0 };
        let ids = (0..ids).map(|_| cur.u64()).collect::<Result<_, _>>()?;
        let bytes: Box<[u8]> = cur
            .take(usize::try_from(len).map_err(|_| corrupt())?)?
            .into();
        let mut checked = None;
        for r in &records {
            if r.geom.range().end > bytes.len() || r.geom.len == 0 {
                return Err(corrupt());
            }
            if checked != Some(r.props) {
                let row = bytes.get(r.props.range()).ok_or_else(corrupt)?;
                packed_props::validate(names, row)?;
                checked = Some(r.props);
            }
        }
        Ok(Self {
            names: names.clone(),
            grid,
            layer,
            seq_base,
            price: records.iter().map(Record::price).sum(),
            records,
            ids,
            bytes,
        })
    }
}

/// A [`Run`] being gathered.
#[derive(Default)]
pub(super) struct RunBuilder {
    records: Vec<Record>,
    ids: Vec<u64>,
    bytes: Vec<u8>,
    /// The row last pushed, and where its properties and the geometry its
    /// tiles share went.
    row: Option<(usize, Span, Option<Span>)>,
}

/// One member to push: `row` tells its feature from the one before.
pub(super) struct NewMember<'a> {
    pub(super) row: usize,
    pub(super) key: u64,
    pub(super) seq: u64,
    pub(super) id: Option<u64>,
    pub(super) bbox: GapBox,
    pub(super) props: packed_props::RowBytes<'a>,
    pub(super) geom: NewGeom<'a>,
}

/// A member's geometry to store.
pub(super) enum NewGeom<'a> {
    Point(geo::Point<f64>),
    /// Packed bytes, and whether the row's other members share them.
    Packed(&'a [u8], bool),
}

impl RunBuilder {
    pub(super) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The buffer's length once `m` is pushed.
    fn len_with(&self, m: &NewMember<'_>) -> usize {
        let (props, whole) = match self.row {
            Some((row, _, whole)) if row == m.row => (0, whole),
            _ => (m.props.get().len(), None),
        };
        let geom = match m.geom {
            NewGeom::Point(_) => 16,
            NewGeom::Packed(_, true) if whole.is_some() => 0,
            NewGeom::Packed(bytes, _) => bytes.len(),
        };
        self.bytes.len() + props + geom
    }

    /// Whether `m` goes in this run, not in the next.
    pub(super) fn fits(&self, m: &NewMember<'_>) -> bool {
        let records = (self.records.len() + 1) * std::mem::size_of::<Record>();
        self.is_empty() || records.max(self.len_with(m)) <= RUN_BYTES
    }

    fn store(&mut self, bytes: &[u8]) -> Span {
        let at = self.bytes.len() as u32;
        self.bytes.extend_from_slice(bytes);
        let len = bytes.len() as u32;
        Span { at, len }
    }

    pub(super) fn push(&mut self, m: &NewMember<'_>) -> Result<(), ExportError> {
        if self.len_with(m) > MAX_RUN_BYTES {
            return Err(ExportError::Io(std::io::Error::other(
                "a feature's properties and geometry pass the 4 GiB the export can carry",
            )));
        }
        let (props, mut whole) = match self.row {
            Some((row, props, whole)) if row == m.row => (props, whole),
            _ => (self.store(m.props.get()), None),
        };
        let geom = match m.geom {
            NewGeom::Point(p) => {
                let at = self.bytes.len() as u32;
                self.bytes.extend_from_slice(&p.x().to_le_bytes());
                self.bytes.extend_from_slice(&p.y().to_le_bytes());
                let len = Span::POINT;
                Span { at, len }
            }
            NewGeom::Packed(bytes, true) => match whole {
                Some(span) => span,
                None => *whole.insert(self.store(bytes)),
            },
            NewGeom::Packed(bytes, false) => self.store(bytes),
        };
        self.row = Some((m.row, props, whole));
        self.records.push(Record {
            key: m.key,
            seq: m.seq,
            bbox: m.bbox,
            props,
            geom,
        });
        self.ids.extend(m.id);
        Ok(())
    }

    /// The run, its buffers copied to their exact size, and room for another.
    pub(super) fn finish(&mut self, names: PropertyNames, grid: Grid) -> Run {
        let run = Run {
            names,
            grid,
            layer: 0,
            seq_base: 0,
            records: self.records.as_slice().into(),
            ids: self.ids.as_slice().into(),
            bytes: self.bytes.as_slice().into(),
            price: self.records.iter().map(Record::price).sum(),
        };
        self.records.clear();
        self.ids.clear();
        self.bytes.clear();
        self.row = None;
        run
    }
}

/// `runs` of one layer as runs in `order`, to be encoded after the layers whose
/// sequence numbers end at `seq_base`. Also returns where this one's end.
pub(super) fn join_layer(
    runs: Vec<Run>,
    order: &FeatureOrder,
    (layer, seq_base): (u16, u64),
) -> Result<(Vec<Run>, u64), ExportError> {
    let mut members: Vec<Member<(usize, usize)>> = Vec::new();
    for (r, run) in runs.iter().enumerate() {
        let props = Arc::new(run.bytes.to_vec());
        for (i, m) in run.records.iter().enumerate() {
            members.push(Member {
                key: m.key,
                seq: m.seq,
                rank: 0,
                geom: (r, i),
                props: SharedProps::part_of(run.names.clone(), props.clone(), m.props.range()),
                id: run.ids.get(i).copied(),
                bbox: m.bbox,
                layer,
            });
        }
    }
    sort_members_for_encode(&mut members, order);
    let end = members.iter().map(|m| seq_base + m.seq + 1).max();
    let (mut out, mut open) = (Vec::new(), RunBuilder::default());
    let placed = |run: Run| Run {
        layer,
        seq_base,
        ..run
    };
    let Some(first) = runs.first() else {
        return Ok((out, seq_base));
    };
    for (row, m) in members.iter().enumerate() {
        let run = &runs[m.geom.0];
        let record = &run.records[m.geom.1];
        let geom = match record.geom.len {
            Span::POINT => match run.geometry(record)? {
                Geometry::Point(p) => NewGeom::Point(p),
                _ => return Err(spill_corrupt()),
            },
            _ => NewGeom::Packed(&run.bytes[record.geom.range()], false),
        };
        let new = NewMember {
            row,
            key: m.key,
            seq: m.seq,
            id: m.id,
            bbox: m.bbox,
            props: m.props.row_bytes(),
            geom,
        };
        if !open.fits(&new) {
            out.push(placed(open.finish(first.names.clone(), first.grid)));
        }
        open.push(&new)?;
    }
    out.push(placed(open.finish(first.names.clone(), first.grid)));
    Ok((out, end.unwrap_or(seq_base)))
}

/// Where a member is, for sorting.
#[derive(Clone, Copy)]
struct At {
    key: u64,
    seq: u64,
    run: u32,
    record: u32,
}

/// A partition's runs, and its members' places in tile order. A run is freed
/// once every tile that has members in it is unpacked.
pub(super) struct TileRuns {
    /// Each run, and its members not yet unpacked.
    runs: Vec<Mutex<(Option<Arc<Run>>, usize)>>,
    places: Vec<At>,
}

/// Members a pool task of [`TileRuns::unpack`] takes at least: a usual tile is
/// one task, and a coarse tile of millions is no serial prologue to its encode.
const UNPACK_MIN_MEMBERS: usize = 4096;

impl TileRuns {
    /// `runs`' members by tile and, within one, by `seq`, or as they are when
    /// the runs are `joined` layers already in order.
    pub(super) fn new(runs: Vec<Run>, joined: bool) -> Self {
        let mut places = Vec::with_capacity(runs.iter().map(Run::len).sum());
        for (run, r) in (0..).zip(&runs) {
            places.extend((0..).zip(&r.records).map(|(record, m)| At {
                key: m.key,
                seq: if joined { 0 } else { m.seq },
                run,
                record,
            }));
        }
        sort_chunked(&mut places, |at| (at.key, at.seq, at.run, at.record));
        let runs = runs
            .into_iter()
            .map(|r| {
                let n = r.len();
                Mutex::new((Some(Arc::new(r)), n))
            })
            .collect();
        Self { runs, places }
    }

    /// The tiles, in key order: each one's place in [`Self::unpack`].
    pub(super) fn tiles(&self) -> Vec<std::ops::Range<usize>> {
        let mut start = 0;
        self.places
            .chunk_by(|a, b| a.key == b.key)
            .map(|tile| {
                start += tile.len();
                start - tile.len()..start
            })
            .collect()
    }

    pub(super) fn key(&self, tile: &std::ops::Range<usize>) -> u64 {
        self.places[tile.start].key
    }

    /// One tile's members with their geometries unpacked, for its encode. Call
    /// it once a tile.
    pub(super) fn unpack(&self, tile: std::ops::Range<usize>) -> Result<Vec<Member>, ExportError> {
        let places = &self.places[tile];
        if places.len() < 2 * UNPACK_MIN_MEMBERS {
            return self.unpack_part(places);
        }
        let chunks: Vec<&[At]> = places.chunks(UNPACK_MIN_MEMBERS).collect();
        let parts = crate::owner_map::owner_map_into(chunks, |part| self.unpack_part(part));
        let mut members = Vec::with_capacity(places.len());
        for part in parts {
            members.append(&mut part?);
        }
        Ok(members)
    }

    fn unpack_part(&self, places: &[At]) -> Result<Vec<Member>, ExportError> {
        let lock =
            |run: u32| (self.runs[run as usize].lock()).unwrap_or_else(PoisonError::into_inner);
        let mut names: Option<PropertyNames> = None;
        let mut members = Vec::with_capacity(places.len());
        for g in places.chunk_by(|a, b| a.run == b.run) {
            let run = (lock(g[0].run).0.clone()).expect("a tile is unpacked once");
            // The members' property rows are copied, and share one table for all
            // of equal names: the pool's threads must not share a count (#803).
            // A buffer a run is as small as one ([`RUN_BYTES`]).
            let rows = || g.iter().map(|at| run.records[at.record as usize].props);
            let mut props = Vec::with_capacity(rows().map(|r| r.range().len()).sum());
            rows().for_each(|row| props.extend_from_slice(&run.bytes[row.range()]));
            let (props, mut start) = (Arc::new(props), 0);
            let names = match &mut names {
                Some(names) if *names == run.names => names,
                other => other.insert(run.names.iter().cloned().collect::<Vec<_>>().into()),
            };
            for at in g {
                let r = &run.records[at.record as usize];
                let row = start..start + r.props.range().len();
                start = row.end;
                members.push(Member {
                    key: r.key,
                    seq: r.seq + run.seq_base,
                    rank: point_rank(r.seq),
                    geom: run.geometry(r)?,
                    props: SharedProps::part_of(names.clone(), props.clone(), row),
                    id: run.ids.get(at.record as usize).copied(),
                    bbox: r.bbox,
                    layer: run.layer,
                });
            }
            drop(run);
            let done = {
                let mut slot = lock(g[0].run);
                slot.1 -= g.len();
                (slot.1 == 0).then(|| slot.0.take())
            };
            drop(done);
        }
        Ok(members)
    }
}
