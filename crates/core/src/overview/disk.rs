//! One conservative disk footprint per conversion, grouped by destination volume.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::input_set::{ConvertSource, RowGroupSelection};

use super::convert::{ConvertError, ConvertOptions};
use super::level::MemoryProfile;
use super::levels::writer::Layout;
use super::memory::MemoryBudget;
use super::stream::select_row_groups_streaming;
use super::tiles::SpaceRemedies;

const MARGIN_DENOM: u64 = 20;
/// A vertex in the source geometry: two doubles.
const SOURCE_VERTEX_BYTES: u64 = 16;
/// A packed one ([`crate::world`]): two varints of the step from the vertex
/// before it, 4 bytes each on a z14 grid whatever the step.
const PACKED_VERTEX_BYTES: f64 = 8.0;
/// What a packed geometry takes besides: its length, its kind, and a first
/// vertex as steps from the world's corner. Most of a point's bytes.
const PACKED_GEOMETRY_BYTES: u64 = 8;

/// The kept features and their vertices, by the power of two of a feature's
/// vertex count (#840): a level's geometry is priced from it, in constant
/// memory, before anything is written.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct GeometrySizes([(u64, u64); 32]);

impl GeometrySizes {
    pub(super) fn note(&mut self, vertices: u64) {
        let class = vertices.max(1).ilog2().min(31) as usize;
        self.0[class].0 += 1;
        self.0[class].1 += vertices;
    }

    pub(super) fn merge(&mut self, other: &Self) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a = (a.0 + b.0, a.1 + b.1);
        }
    }

    /// The share of one shard, which can hold the largest feature.
    pub(super) fn prorate(&mut self, ratio: f64) {
        let share = |n: u64| (n as f64 * ratio).ceil() as u64;
        for (class, (features, vertices)) in self.0.iter_mut().enumerate() {
            *features = share(*features);
            *vertices = (*vertices).min(share(*vertices) + most_vertices(class));
        }
    }

    /// The most vertices that `features` features have: coarse levels draw
    /// the largest, and simplification only shrinks them.
    fn largest(&self, features: usize) -> u64 {
        let mut left = features as u64;
        let classes = self.0.iter().enumerate().rev();
        let vertices = classes.map(|(class, &(count, vertices))| {
            let taken = left.min(count);
            left -= taken;
            vertices.min(taken.saturating_mul(most_vertices(class)))
        });
        vertices.fold(0, u64::saturating_add)
    }
}

/// The largest vertex count in a class of [`GeometrySizes`].
fn most_vertices(class: usize) -> u64 {
    (2 << class) - 1
}

// shortcut: empirical export allowance, not a fanout/codec bound; upgrade
// at the export owner if remeasurement underprices archive/member spill.
// Charge the archive destination while the intermediate remains. Half an estimated
// intermediate is the smallest positive half-step covering all seven #872
// peaks: I_est/peak GiB = Madagascar .257/.192, Moldova .85/.736,
// Places 5.69/3.425, BR_MT filtered (auto/bounded) 4.2/2.965, all 9.4/4.91,
// segments 7.3/6.15 (those peaks included export member spill: under bounded
// it is now priced separately as "export member spill"; under auto this
// allowance is what covers it). I_est already exceeds I_actual.
const OUTPUT_PER_INTERMEDIATE: (u64, u64) = (1, 2);
// shortcut: empirical, not derived from the member encoding. Export's member
// spill holds the finest levels' full-detail rows, which the pass-2 row price
// undercounts: measured/priced was 1.95x (BR_MT filtered, bounded, 16 cores:
// 2.94 vs 1.51 GiB) and 1.40x (segments). 3x leaves 50% over the worst.
// Upgrade by pricing `Partition::members` and the member codec at export.
const MEMBER_SPILL_FACTOR: u64 = 3;

/// Warnings core emits through diagnostics reach both frontends.
pub(super) const CORE_REMEDIES: SpaceRemedies<'_> = SpaceRemedies {
    spill_dir: "--spill-dir (CLI) or spill_dir (Python)",
    keep_overview: "--keep-overview (CLI) or keep_overview (Python)",
};

#[derive(Debug, Default)]
pub(super) struct DiskFootprint {
    components: Vec<Component>,
    post_pass1: bool,
}

#[derive(Debug)]
struct Component {
    dir: PathBuf,
    name: &'static str,
    bytes: u64,
    projected: bool,
    /// Coexistent bytes: while the overview is written, then the export.
    /// Empty means this component is resident throughout.
    phases: Vec<u64>,
}

/// Raw payload and framing bounds. Only the post-pass-1 intermediate payload
/// uses the input's compression ratio; staging and pre-read projections stay
/// raw. The payload shares `MemoryBudget`'s sink sizing, augmented by every
/// selected property column's footer weight and IPC schema/batch framing.
#[derive(Debug, Clone, Copy)]
struct RawSinkSize {
    payload: u64,
    /// The geometry column's own bytes.
    geometry: u64,
    framing: u64,
    intermediate_factor: f64,
    /// The same of the geometry column alone.
    geometry_factor: f64,
}

impl RawSinkSize {
    fn from_source(
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        options: &ConvertOptions,
    ) -> Result<Self, ConvertError> {
        let schema = source.schema()?;
        let rows = source.selected_row_count(selection)?.max(0) as u64;
        let mut columns = 0u64;
        let mut compressed = 0u64;
        let mut uncompressed = 0u64;
        let geometry_column =
            (source.resolved_schema()?.geometry_name()).and_then(|name| schema.index_of(name).ok());
        let mut geometry_factor = 1.0;
        for column in 0..schema.fields().len() {
            columns = columns.saturating_add(source.selected_column_bytes(selection, column)?);
            let (c, u) = source.selected_column_compression_bytes(selection, column)?;
            compressed = compressed.saturating_add(c);
            uncompressed = uncompressed.saturating_add(u);
            if geometry_column == Some(column) {
                geometry_factor = intermediate_bytes_per_arrow_byte(c, u);
            }
        }
        let geometry = geometry_column
            .map(|column| source.selected_column_bytes(selection, column))
            .transpose()?;
        let avg_geometry = geometry
            .filter(|_| rows > 0)
            .map(|bytes| bytes.div_ceil(rows));
        let sink = rows.saturating_mul(
            MemoryBudget::with_available(None).output_row_bytes(avg_geometry, None),
        );
        // Arrow's native geometry and property buffers can exceed their
        // encoded Parquet weights. Never size from compressed input bytes.
        let payload = sink.max(columns.saturating_mul(2));
        let groups = selection.map_or(source.num_row_groups_total()? as u64, |s| {
            s.total_selected() as u64
        });
        let batches = rows
            .div_ceil(options.read_batch_size.max(1) as u64)
            .saturating_add(groups);
        let metadata = schema
            .metadata()
            .iter()
            .chain(
                schema
                    .fields()
                    .iter()
                    .flat_map(|field| field.metadata().iter()),
            )
            .fold(0u64, |sum, (key, value)| {
                sum.saturating_add(key.len() as u64)
                    .saturating_add(value.len() as u64)
            });
        let names = schema.fields().iter().fold(0u64, |sum, field| {
            sum.saturating_add(field.name().len() as u64)
        });
        let schema_bytes = 8192u64
            .saturating_add((schema.fields().len() as u64).saturating_mul(1024))
            .saturating_add(metadata.saturating_add(names).saturating_mul(2));
        Ok(Self {
            payload,
            geometry: geometry.unwrap_or(0),
            framing: schema_bytes.saturating_add(batches.saturating_mul(4096)),
            intermediate_factor: intermediate_bytes_per_arrow_byte(compressed, uncompressed),
            geometry_factor,
        })
    }

    fn bytes(self, copies: usize, levels: usize) -> u64 {
        self.payload
            .saturating_mul(copies as u64)
            .saturating_add(self.framing.saturating_mul(levels as u64))
    }
}

fn intermediate_bytes_per_arrow_byte(compressed: u64, uncompressed: u64) -> f64 {
    if uncompressed == 0 {
        return 1.0;
    }
    // A bare input ratio underprices BR_MT's filtered intermediate (0.335
    // vs 0.358 of the raw estimate). The 2x margin is empirical (a bare ratio missed BR_MT
    // by 7%), not derived; capped at raw.
    (2.0 * compressed as f64 / uncompressed as f64).min(1.0)
}

impl DiskFootprint {
    /// The footprint before anything is read, for an overview at `overview`.
    pub(super) fn conversion(
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        options: &ConvertOptions,
        overview: Option<&Path>,
    ) -> Result<Self, ConvertError> {
        // The `tiles` facade sizes before the passes select (#817 R1): select
        // here as they will, or a `--bbox` is sized as the whole input.
        let derived = if selection.is_none()
            && (options.bbox.is_some() || options.mask.is_some() || options.shard.is_some())
        {
            source.resolved_schema()?.crs().and_then(|crs| {
                // An unusable mask fails the preflight later; size without it.
                let mask = options.mask.as_ref().and_then(|m| {
                    super::mask::load_projected(m, crs, &crate::diagnostics::Diagnostics::silent())
                        .ok()
                });
                let bbox = options.bbox.map(|b| super::convert::BboxQuery::new(&b));
                let mask = super::mask::mask_query(mask.as_ref());
                select_row_groups_streaming(
                    source,
                    bbox.as_ref(),
                    mask.as_ref(),
                    None,
                    options.shard_read(),
                )
                .ok()
                .flatten()
            })
        } else {
            None
        };
        let selection = selection.or(derived.as_ref());
        let mut footprint = Self::default();
        let scratch = options.spill_dir.clone().unwrap_or_else(std::env::temp_dir);
        // The staging owner accounts for projected columns and selected row groups.
        let part_bytes = source.staging_plan(selection)?.part_bytes();
        let staged = match super::convert::rolling_stage_window(source, selection, options) {
            Some(window) => super::read::rolling_peak_bytes(&part_bytes, window),
            None => part_bytes.iter().fold(0, |a: u64, &b| a.saturating_add(b)),
        };
        footprint.add(&scratch, "staged input", staged, false);
        if let Some(output) = overview {
            let levels = options.levels.resolve(options.gsd_base)?;
            let retained: Vec<_> = levels
                .iter()
                .filter(|(_, zoom)| {
                    options
                        .zoom_ceiling
                        .is_none_or(|ceiling| zoom.is_none_or(|z| z <= ceiling))
                })
                .collect();
            let raw = RawSinkSize::from_source(source, selection, options)?;
            // Each row once and nothing spilled (#840), with the geometry that
            // each level draws, which is no larger packed than in the input.
            // The cluster counts are not known yet.
            let drawn = raw.geometry.saturating_mul(retained.len() as u64);
            let intermediate = raw.bytes(1, 1).saturating_add(drawn);
            // Raw bytes: an upper bound for either temp codec and a kept
            // ZSTD overview alike.
            footprint.add(
                parent_dir(output),
                "intermediate overview",
                intermediate,
                true,
            );
        }
        footprint.log_projection();
        Ok(footprint)
    }

    /// The footprint after the assignment, from the rows it kept: `rows` rows
    /// of `price` bytes in the file, `drawn_price` for each of the levels'
    /// `level_rows` in the export. Both prices hold an average geometry of
    /// `avg` bytes, which `sizes` replaces: a level's is packed, and only a
    /// [`Layout::Product`] keeps the source's too. Fully staged input already
    /// occupies disk, so the probe's free bytes account for it; rolling
    /// windows were freed after pass 1 and are staged again by the read.
    pub(super) fn rows_once(
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        options: &ConvertOptions,
        (overview, archive, layout): (&Path, Option<&Path>, Layout),
        (rows, price): (usize, u64),
        (level_rows, drawn_price): (&[usize], u64),
        (sizes, avg): (&GeometrySizes, u64),
    ) -> Result<Self, ConvertError> {
        let raw = RawSinkSize::from_source(source, selection, options)?;
        let attributes =
            |rows: usize, price: u64| (rows as u64).saturating_mul(price.saturating_sub(avg));
        let stored = |bytes: u64| {
            ((bytes as f64 * raw.intermediate_factor).ceil() as u64).saturating_add(raw.framing)
        };
        let mut footprint = Self {
            post_pass1: true,
            ..Self::default()
        };
        let scratch = options.spill_dir.clone().unwrap_or_else(std::env::temp_dir);
        // Two phases: the read that writes the file, then the export.
        if let Some(window) = source.rolling_stage_window() {
            let part_bytes = source.staging_plan(selection)?.part_bytes();
            let staged = super::read::rolling_peak_bytes(&part_bytes, window);
            footprint.add_phased(&scratch, "staged input", staged, vec![staged, 0]);
        }
        let drawn = level_rows
            .iter()
            .fold(0, |n: usize, &l| n.saturating_add(l));
        let vertices = (level_rows.iter())
            .map(|&features| sizes.largest(features))
            .fold(0, u64::saturating_add);
        // Coordinates that compress in the input do so here too.
        let source_vertex = SOURCE_VERTEX_BYTES as f64 * raw.geometry_factor;
        let priced = |vertices: u64, bytes: f64| (vertices as f64 * bytes).ceil() as u64;
        let packed = priced(vertices, source_vertex.min(PACKED_VERTEX_BYTES))
            .saturating_add((drawn as u64).saturating_mul(PACKED_GEOMETRY_BYTES));
        let kept = match layout {
            Layout::Working => 0,
            Layout::Product => priced(sizes.largest(rows), source_vertex),
        };
        let file = stored(attributes(rows, price))
            .saturating_add(kept)
            .saturating_add(packed);
        footprint.add_phased(
            parent_dir(overview),
            "intermediate overview",
            file,
            vec![file; 2],
        );
        if let Some(archive) = archive {
            let output = stored(attributes(drawn, drawn_price))
                .saturating_add(packed)
                .div_ceil(OUTPUT_PER_INTERMEDIATE.1)
                .saturating_mul(OUTPUT_PER_INTERMEDIATE.0);
            footprint.add_phased(
                parent_dir(archive),
                "output archive",
                output,
                vec![0, output],
            );
            if matches!(options.profile, MemoryProfile::Bounded) {
                let largest = level_rows.iter().copied().max().unwrap_or(0);
                let geometry = sizes.largest(largest).saturating_mul(SOURCE_VERTEX_BYTES);
                let members = attributes(largest, drawn_price)
                    .saturating_add(geometry)
                    .saturating_mul(MEMBER_SPILL_FACTOR);
                footprint.add_phased(&scratch, "export member spill", members, vec![0, members]);
            }
        }
        footprint.log_projection();
        Ok(footprint)
    }

    fn log_projection(&self) {
        let phase = if self.post_pass1 {
            "after pass 1"
        } else {
            "pre-read"
        };
        log::info!(
            "[disk] {phase} projected footprint: {}",
            self.components
                .iter()
                .filter(|c| self.post_pass1 || c.projected)
                .map(|c| format!(
                    "{} {:.3} MiB in {}",
                    c.name,
                    c.bytes as f64 / (1u64 << 20) as f64,
                    c.dir.display()
                ))
                .collect::<Vec<_>>()
                .join(" + "),
        );
    }

    /// `tiles --layer-column` (#821): the split's uncompressed copy of the
    /// selected input, staged in `dir`.
    pub(super) fn add_staged_layers(
        &mut self,
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        options: &ConvertOptions,
        dir: &Path,
    ) -> Result<(), ConvertError> {
        let raw = RawSinkSize::from_source(source, selection, options)?;
        self.add(dir, "staged layers", raw.bytes(1, 1), false);
        Ok(())
    }

    fn add(&mut self, dir: &Path, name: &'static str, bytes: u64, projected: bool) {
        if bytes > 0 {
            self.components.push(Component {
                dir: dir.to_path_buf(),
                name,
                bytes,
                projected,
                phases: Vec::new(),
            });
        }
    }

    /// A component whose coexistent bytes differ per phase (see [`Component::phases`]).
    fn add_phased(&mut self, dir: &Path, name: &'static str, bytes: u64, phases: Vec<u64>) {
        self.add(dir, name, bytes, false);
        if bytes > 0 {
            self.components.last_mut().unwrap().phases = phases;
        }
    }

    pub(super) fn warning(&self, remedies: SpaceRemedies<'_>) -> Option<String> {
        self.warning_with(remedies, |dir| {
            let dir = existing_ancestor(dir)?;
            Some((volume_key(dir)?, probe_available_space(dir)?))
        })
    }

    /// Sum co-resident parts on this volume before taking the maximum.
    fn peak_bytes(&self, components: &[&Component]) -> u64 {
        let phases = self
            .components
            .iter()
            .map(|c| c.phases.len())
            .max()
            .unwrap_or(0)
            .max(1);
        (0..phases)
            .map(|i| {
                components.iter().fold(0u64, |sum, c| {
                    sum.saturating_add(c.phases.get(i).copied().unwrap_or(c.bytes))
                })
            })
            .max()
            .unwrap_or(0)
    }

    /// Inject volume identity as well as free bytes: distinct directories on
    /// one filesystem must be summed before applying the single margin.
    pub(super) fn warning_with(
        &self,
        remedies: SpaceRemedies<'_>,
        mut probe: impl FnMut(&Path) -> Option<(String, u64)>,
    ) -> Option<String> {
        let mut volumes: BTreeMap<String, (Vec<&Component>, u64, Vec<String>)> = BTreeMap::new();
        for component in &self.components {
            if component.projected && !self.post_pass1 {
                continue;
            }
            let Some((volume, available)) = probe(&component.dir) else {
                continue;
            };
            let entry = volumes
                .entry(volume)
                .or_insert_with(|| (Vec::new(), available, Vec::new()));
            entry.0.push(component);
            entry.1 = entry.1.min(available);
            entry
                .2
                .push(format!("{} in {}", component.name, component.dir.display()));
        }
        let gib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let phase = if self.post_pass1 { " after pass 1" } else { "" };
        let warnings: Vec<_> = volumes
            .into_values()
            .filter_map(|(components, available, parts)| {
                let estimate = self.peak_bytes(&components);
                let need = estimate.saturating_add(estimate / MARGIN_DENOM);
                (available < need).then(|| {
                    format!(
                "projected disk footprint{phase} may not fit: {} need approximately {:.1} GiB; \
                 their volume has {:.1} GiB free ({:.1} GiB short, including a 5% margin). \
                 Point {} (or {}) at a roomier volume, or free up space first.",
                parts.join(" + "), gib(estimate), gib(available), gib(need - available),
                remedies.spill_dir, remedies.keep_overview)
                })
            })
            .collect();
        (!warnings.is_empty()).then(|| warnings.join("\n"))
    }
}

/// The directory a file lands in; the current directory for a bare name.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn existing_ancestor(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|path| path.is_dir())
}

fn volume_key(dir: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("device:{}", std::fs::metadata(dir).ok()?.dev()))
    }
    #[cfg(not(unix))]
    {
        let absolute = dir.canonicalize().ok()?;
        Some(absolute.ancestors().last()?.display().to_string())
    }
}

/// The only filesystem free-space probe used by overview preflights.
fn probe_available_space(dir: &Path) -> Option<u64> {
    fs4::available_space(dir).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMEDIES: SpaceRemedies<'_> = SpaceRemedies {
        spill_dir: "--spill-dir",
        keep_overview: "--keep-overview",
    };

    /// The footprint after pass 1 of rows of `price` bytes, every one of them
    /// drawn at the level with the most.
    fn after(
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        options: &ConvertOptions,
        paths: (&Path, Option<&Path>),
        level_rows: &[usize],
        price: u64,
    ) -> DiskFootprint {
        let kept = level_rows.iter().copied().max().unwrap_or(0);
        let paths = (paths.0, paths.1, Layout::Working);
        let (rows, drawn) = ((kept, price), (level_rows, price));
        let sizes = (&GeometrySizes::default(), 0);
        DiskFootprint::rows_once(source, selection, options, paths, rows, drawn, sizes).unwrap()
    }

    /// The bytes of the component `name`, 0 where there is none.
    fn part(disk: &DiskFootprint, name: &str) -> u64 {
        let found = disk.components.iter().find(|c| c.name == name);
        found.map_or(0, |c| c.bytes)
    }

    /// #840: before the passes too, the file is priced above what it takes and
    /// below a copy of every row a level.
    #[test]
    fn a_feature_once_file_is_priced_before_the_passes() {
        use super::super::levels::writer::Layout;
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in"), dir.path().join("out"));
        let lines: Vec<_> = (0..2_000)
            .map(|i| {
                let (x, y) = (f64::from(i % 50) * 3.0 - 75.0, f64::from(i / 50));
                let line = (0..60).map(|k| {
                    let t = f64::from(k) * 0.05;
                    (x + t, y + (t * 7.0 + f64::from(i)).sin() * 0.4)
                });
                Some(geo::Geometry::LineString(line.collect()))
            })
            .collect();
        super::super::testutil::write_input(&input, &lines, false, None);
        let options =
            ConvertOptions::default().with_levels(super::super::convert::LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 10,
            });
        let source = ConvertSource::resolve_path(&input).unwrap();
        let disk = DiskFootprint::conversion(&source, None, &options, Some(&out)).unwrap();
        let file = part(&disk, "intermediate overview");
        let raw = RawSinkSize::from_source(&source, None, &options).unwrap();
        let shape = super::super::stream::FileShape {
            layout: Layout::Product,
            extent: 4096,
        };
        super::super::convert::convert_to_overviews_shape(&input, &out, &options, shape).unwrap();
        let actual = std::fs::metadata(&out).unwrap().len();
        let copies = raw.bytes(11, 11);
        assert!(actual < file && file < copies, "{actual} {file} {copies}");
    }

    /// #840: the file holds a row once, and grows with the levels only by the
    /// geometry they draw; the export's parts grow with all of a row.
    #[test]
    fn a_feature_once_file_is_priced_by_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1., 2.)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let options = ConvertOptions {
            profile: MemoryProfile::Bounded,
            ..Default::default()
        };
        let mut sizes = GeometrySizes::default();
        (0..100_000).for_each(|_| sizes.note(15));
        let priced =
            |sizes: &GeometrySizes, level_rows: &[usize], archive: Option<&Path>, layout| {
                let out = dir.path().join("out.parquet");
                let disk = DiskFootprint::rows_once(
                    &source,
                    None,
                    &options,
                    (&out, archive, layout),
                    (100_000, 1_600),
                    (level_rows, 400),
                    (sizes, 240),
                )
                .unwrap();
                let of = |name| part(&disk, name);
                (
                    of("intermediate overview"),
                    of("output archive"),
                    of("export member spill"),
                )
            };
        let archive = dir.path().join("out.pmtiles");
        let few = priced(&sizes, &[10, 100_000], Some(&archive), Layout::Working);
        let many = priced(
            &sizes,
            &[100_000, 100_000, 100_000],
            Some(&archive),
            Layout::Working,
        );
        let added = |rows: u64| rows * (120 + PACKED_GEOMETRY_BYTES);
        assert_eq!(many.0 - few.0, added(300_000 - 100_010));
        assert!(many.1 > 2 * few.1, "{few:?} {many:?}");
        assert_eq!(few.2, 100_000 * 400 * MEMBER_SPILL_FACTOR);
        let (file, no_archive, no_members) = priced(&sizes, &[10, 100_000], None, Layout::Product);
        let source = 100_000 * 240;
        assert_eq!((file, no_archive, no_members), (few.0 + source, 0, 0));
        // A level that draws 5 features can draw the 5 with all the vertices.
        (0..5).for_each(|_| sizes.note(1 << 20));
        let (_, output, members) = priced(&sizes, &[5], Some(&archive), Layout::Working);
        let packed = 5 * (8 << 20);
        assert!(
            output >= packed / 2 && members >= packed,
            "{output} {members}"
        );
    }

    proptest::proptest! {
        /// A level is never priced under the largest features it can draw,
        /// nor over twice them; a shard's share still holds the largest.
        #[test]
        fn the_largest_features_are_never_underpriced(
            mut vertices in proptest::collection::vec(1u64..100_000, 1..200),
            drawn in 0usize..250,
            split in 0usize..200,
        ) {
            let (a, b) = vertices.split_at(split.min(vertices.len()));
            let of = |v: &[u64]| {
                let mut sizes = GeometrySizes::default();
                v.iter().for_each(|&n| sizes.note(n));
                sizes
            };
            let mut sizes = of(a);
            sizes.merge(&of(b));
            proptest::prop_assert_eq!(&sizes, &of(&vertices));
            vertices.sort_unstable_by(|a, b| b.cmp(a));
            let real = vertices.iter().take(drawn).sum::<u64>();
            let priced = sizes.largest(drawn);
            proptest::prop_assert!(real <= priced && priced <= 2 * real);
            sizes.prorate(0.1);
            proptest::prop_assert!(sizes.largest(1) >= vertices[0]);
        }
    }

    /// What is left out of the price after pass 1 is a disk that fills up
    /// near the end of a run that was told it would fit.
    #[test]
    fn a_kept_file_is_smaller_than_its_price_after_pass_1() {
        use super::super::convert::LevelPlan;
        if !crate::test_log::install() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in"), dir.path().join("out"));
        let at = |i: u32| (f64::from(i % 50) * 0.1, f64::from(i / 50) * 0.1);
        // Coordinates that do not compress, and ones that do.
        let ring = |i: u32, wobble: bool| {
            let (x, y) = at(i);
            let point = |k: u32| {
                let t = f64::from(k) * std::f64::consts::TAU / 200.0;
                let r = if wobble {
                    0.04 + 0.004 * (f64::from(i * 200 + k) * 12.9898).sin()
                } else {
                    0.04
                };
                (x + r * t.cos(), y + r * t.sin())
            };
            Some(geo::Geometry::Polygon(geo::Polygon::new(
                (0..200).map(point).collect(),
                vec![],
            )))
        };
        let chained = |i: u32| {
            let (x, y) = at(i);
            let vertex = |k: u32| (x + f64::from(k) * 0.01, y + 0.001 * f64::from(k % 2));
            Some(geo::Geometry::LineString((0..=10).map(vertex).collect()))
        };
        // Nearly every vertex is in the few polygons that coarse levels draw.
        let skewed = |i: u32| {
            let (n, r) = if i < 5 { (10_000, 5.0) } else { (4, 0.0001) };
            let (x, y) = at(i % 2_500);
            let point = |k: u32| {
                let t = f64::from(k) * std::f64::consts::TAU / f64::from(n);
                let r = r * (1.0 + 0.1 * (f64::from(i * 200 + k) * 12.9898).sin());
                (x + r * t.cos(), y + r * t.sin())
            };
            Some(geo::Geometry::Polygon(geo::Polygon::new(
                (0..n).map(point).collect(),
                vec![],
            )))
        };
        // Anywhere: neither a coordinate nor a step to the next compresses.
        let point = |i: u32| {
            let mut bits = u64::from(i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            bits ^= bits >> 27;
            let part = |bits: u64| (bits & 0xffff_ffff) as f64 / f64::from(u32::MAX) - 0.5;
            let (x, y) = (part(bits) * 300.0, part(bits >> 32) * 150.0);
            Some(geo::Geometry::Point(geo::Point::new(x, y)))
        };
        let inputs: [(&str, Vec<_>); 6] = [
            ("skewed", (0..5_000).map(skewed).collect()),
            // Its attributes compress far better than its geometry.
            ("text", (0..5_000).map(skewed).collect()),
            ("rough", (0..500).map(|i| ring(i, true)).collect()),
            ("smooth", (0..500).map(|i| ring(i, false)).collect()),
            ("lines", (0..5_000).map(chained).collect()),
            ("points", (0..20_000).map(point).collect()),
        ];
        let defaults = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 14,
        });
        let unsimplified = defaults
            .clone()
            .with_simplify(crate::SimplifyOptions::default().with_factor(Some(0.0)));
        let plan = dir.path().join("plan");
        let runs = [
            (
                "defaults",
                defaults.clone().with_save_plan(Some(plan.clone())),
            ),
            ("unsimplified", unsimplified.clone()),
            ("ceiling", defaults.clone().with_zoom_ceiling(Some(5))),
            (
                "unsimplified ceiling",
                unsimplified.clone().with_zoom_ceiling(Some(5)),
            ),
            ("one level", unsimplified.clone().with_zoom_ceiling(Some(0))),
            // The coarse job of a sharded build.
            (
                "planned ceiling",
                (defaults.clone())
                    .with_plan(Some(plan.clone()))
                    .with_zoom_ceiling(Some(5)),
            ),
            // No attribute, whose price is high, hides the geometry's.
            (
                "bare verbatim",
                (defaults.clone().verbatim()).with_properties(crate::PropertySelection {
                    exclude_all: true,
                    ..Default::default()
                }),
            ),
            ("verbatim", defaults.verbatim()),
        ];
        let mut under = Vec::new();
        for (name, geoms) in &inputs {
            let texts = (0..geoms.len()).map(|i| i.to_string() + &"a".repeat(4_000));
            let text = (*name == "text").then(|| {
                let field = arrow_schema::Field::new("text", arrow_schema::DataType::Utf8, false);
                let column = arrow_array::StringArray::from_iter_values(texts);
                (field, std::sync::Arc::new(column) as arrow_array::ArrayRef)
            });
            let zstd = tylertoo_io::test_support::WriterProperties::builder()
                .set_compression(tylertoo_io::test_support::Compression::ZSTD(
                    Default::default(),
                ))
                .build();
            super::super::testutil::write_input_as(
                &input,
                geoms,
                true,
                text.into_iter().collect(),
                Some(zstd),
            );
            for (mode, options) in &runs {
                // Most inputs draw nothing at z0, and text matters where few rows draw.
                let skip = match *name {
                    "skewed" => false,
                    "text" => !["one level", "unsimplified ceiling"].contains(mode),
                    "points" => *mode == "one level",
                    _ => ["one level", "bare verbatim"].contains(mode),
                };
                if skip {
                    continue;
                }
                crate::test_log::take_thread_lines();
                crate::convert_to_overviews(&input, &out, options).unwrap();
                let lines = crate::test_log::take_thread_lines();
                let priced = lines
                    .iter()
                    .find_map(|l| {
                        let part = l.split_once("after pass 1 projected footprint: ")?.1;
                        let size = part.strip_prefix("intermediate overview ")?;
                        size.split_once(" MiB")?.0.parse::<f64>().ok()
                    })
                    .unwrap_or_else(|| panic!("{lines:#?}"));
                let written = std::fs::metadata(&out).unwrap().len() as f64 / f64::from(1 << 20);
                if written > priced {
                    under.push(format!("{name} {mode}: {written} > {priced} MiB"));
                }
            }
        }
        assert!(under.is_empty(), "{under:#?}");
    }

    #[test]
    fn convert_only_has_no_output_archive() {
        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1., 2.)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        crate::test_log::take_thread_lines();
        let disk = after(
            &source,
            None,
            &ConvertOptions::default(),
            (&dir.path().join("out.parquet"), None),
            &[1_000, 40_000],
            1_600,
        );
        assert!(!disk
            .components
            .iter()
            .any(|c| matches!(c.name, "output archive" | "export member spill")));
        let warning = disk
            .warning_with(REMEDIES, |_| Some(("same".into(), 0)))
            .unwrap();
        assert!(!warning.contains("output archive"), "{warning}");
        if logging {
            let lines = crate::test_log::take_thread_lines();
            assert!(lines.iter().any(|line| line.starts_with("[disk]")));
            assert!(
                lines.iter().all(|line| !line.contains("output archive")),
                "{lines:#?}"
            );
        }
    }

    #[test]
    fn export_member_spill_is_priced_under_bounded_only() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1., 2.)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let archive = dir.path().join("out.pmtiles");
        let member_spill = |profile| {
            let options = ConvertOptions {
                profile,
                ..ConvertOptions::default()
            };
            after(
                &source,
                None,
                &options,
                (&dir.path().join("out.parquet"), Some(&archive)),
                &[1_000, 40_000],
                1_600,
            )
            .components
            .iter()
            .find(|c| c.name == "export member spill")
            .map(|c| (c.bytes, *c.phases.last().unwrap(), c.phases[0]))
        };
        // The largest level's members.
        assert_eq!(
            member_spill(MemoryProfile::Bounded),
            Some((40_000 * 1_600 * 3, 40_000 * 1_600 * 3, 0))
        );
        assert_eq!(member_spill(MemoryProfile::Auto), None);
        assert_eq!(member_spill(MemoryProfile::Speed), None);
    }

    #[test]
    fn projection_log_does_not_claim_a_cross_volume_peak() {
        let logging = crate::test_log::install();
        let mut disk = DiskFootprint::default();
        disk.add(Path::new("/scratch"), "export member spill", 100, true);
        disk.add(Path::new("/output"), "intermediate overview", 200, true);
        disk.add(Path::new("/staging"), "staged input", 300, false);
        crate::test_log::take_thread_lines();
        disk.log_projection();
        if logging {
            let lines = crate::test_log::take_thread_lines();
            let line = lines
                .iter()
                .find(|line| line.starts_with("[disk]"))
                .unwrap();
            assert!(line.contains("export member spill") && line.contains("intermediate overview"));
            assert!(!line.contains("staged input"), "{line}");
            assert!(!line.contains("simultaneous peak"), "{line}");
        }
    }

    #[test]
    fn the_export_needs_its_output_beside_the_whole_intermediate() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1., 2.)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let archive = dir.path().join("tiles/out.pmtiles");
        let mut disk = after(
            &source,
            None,
            &ConvertOptions::default(),
            (&dir.path().join("out.parquet"), Some(archive.as_path())),
            &[40_000],
            1_600,
        );
        let intermediate = disk
            .components
            .iter()
            .find(|c| c.name == "intermediate overview")
            .unwrap()
            .bytes;
        let output = disk
            .components
            .iter()
            .find(|c| c.name == "output archive")
            .expect("export needs space while the whole intermediate exists");
        assert_eq!(output.bytes, intermediate.div_ceil(2));
        assert_eq!(output.dir, archive.parent().unwrap());
        // Separate volumes each need only their own export-phase bytes.
        let separate = |p: &Path| {
            let bytes = if p == output.dir {
                output.bytes
            } else {
                intermediate
            };
            Some((p.display().to_string(), bytes + bytes / MARGIN_DENOM))
        };
        assert!(disk.warning_with(REMEDIES, separate).is_none());
        for (short_dir, component, absent) in [
            (
                output.dir.as_path(),
                "output archive",
                "intermediate overview",
            ),
            (dir.path(), "intermediate overview", "output archive"),
        ] {
            let warning = disk
                .warning_with(REMEDIES, |p| {
                    let (key, free) = separate(p).unwrap();
                    Some((key, free - u64::from(p == short_dir)))
                })
                .unwrap();
            assert!(warning.contains(component), "{warning}");
            assert!(!warning.contains(absent), "{warning}");
        }
        let peak = intermediate + output.bytes;
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("same".into(), peak + peak / 20)))
            .is_none());
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("same".into(), peak + peak / 20 - 1)))
            .is_some());
        // Fixed staging stays through every phase.
        disk.add(dir.path(), "staged layers", 100, false);
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("same".into(), peak + peak / 20)))
            .is_some());
    }

    #[test]
    fn the_warning_after_pass1_names_cli_and_python_remedies() {
        use crate::diagnostics::{Diagnostic, Diagnostics};

        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let options = ConvertOptions::default();
        let output = dir.path().join("out.parquet");
        // A huge row price forces a warning without writing any output.
        let disk = after(
            &source,
            None,
            &options,
            (&output, None),
            &[1, 1],
            u64::MAX / 4,
        );
        let warning = disk.warning(CORE_REMEDIES).unwrap();
        assert!(warning.contains("after pass 1"), "{warning}");
        assert!(
            warning.contains("--spill-dir (CLI) or spill_dir (Python)"),
            "{warning}"
        );
        assert!(
            warning.contains("--keep-overview (CLI) or keep_overview (Python)"),
            "{warning}"
        );
        let diagnostics = Diagnostics::default();
        crate::test_log::take_thread_lines();
        diagnostics.disk_shortage(warning.clone());
        diagnostics.disk_shortage(warning.clone());
        assert_eq!(
            diagnostics.snapshot(),
            vec![Diagnostic::DiskShortage {
                count: 1,
                message: warning.clone(),
            }]
        );
        assert!(diagnostics.snapshot_for_plan().is_empty());
        assert_eq!(
            serde_json::to_value(&diagnostics.snapshot()[0]).unwrap(),
            serde_json::json!({"kind": "disk_shortage", "count": 1, "message": warning})
        );
        if logging {
            assert_eq!(
                crate::test_log::take_thread_lines()
                    .iter()
                    .filter(|line| line.contains("may not fit"))
                    .count(),
                1
            );
        }
        assert!(!output.exists());
    }

    #[test]
    fn unfiltered_local_input_warns_only_after_pass1() {
        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let options = ConvertOptions::default();
        let output = dir.path().join("out.parquet");
        crate::test_log::take_thread_lines();
        let mut before = DiskFootprint::conversion(&source, None, &options, Some(&output)).unwrap();
        assert!(before
            .warning_with(REMEDIES, |_| Some(("one".into(), 0)))
            .is_none());
        if logging {
            let lines = crate::test_log::take_thread_lines();
            assert!(
                lines.iter().any(
                    |line| line.starts_with("[disk]") && line.contains("intermediate overview")
                ),
                "{lines:#?}"
            );
        }
        // Staging must still warn, without including either projection on
        // the same volume, for both CLI and Python spellings of the remedies.
        before.add(dir.path(), "staged input", 100, false);
        before
            .add_staged_layers(&source, None, &options, dir.path())
            .unwrap();
        for remedies in [
            REMEDIES,
            SpaceRemedies {
                spill_dir: "spill_dir",
                keep_overview: "keep_overview",
            },
        ] {
            let warning = before
                .warning_with(remedies, |_| Some(("one".into(), 0)))
                .unwrap();
            assert!(warning.contains("staged input") && warning.contains("staged layers"));
            assert!(warning.contains(remedies.spill_dir));
            assert!(!warning.contains("intermediate overview"), "{warning}");
        }
        // The unfiltered run still gets a shortage warning before pass 2.
        let warning = after(&source, None, &options, (&output, None), &[1, 1], 1_600)
            .warning_with(REMEDIES, |_| Some(("one".into(), 0)))
            .unwrap();
        assert!(warning.contains("after pass 1"), "{warning}");
        assert!(warning.contains("intermediate overview"), "{warning}");
        assert!(warning.contains("need approximately"), "{warning}");
        assert!(!output.exists(), "the recheck precedes pass-2 output");
    }

    #[test]
    fn intermediate_compression_has_a_twofold_margin_capped_at_raw() {
        for (compressed, uncompressed, expected, actual) in [
            (335, 1_000, 0.670, 0.358), // BR_MT filtered (unfiltered: 0.110)
            (593, 1_000, 1.000, 0.105), // Madagascar
            (163, 1_000, 0.326, 0.083), // Moldova
            (2_000, 1_000, 1.000, 0.0),
            (0, 0, 1.000, 0.0), // no footer payload: retain the raw bound
        ] {
            let factor = intermediate_bytes_per_arrow_byte(compressed, uncompressed);
            assert!((factor - expected).abs() < 1e-12, "{factor} vs {expected}");
            assert!(factor >= actual, "{factor} must cover measured {actual}");
        }
    }

    #[test]
    fn the_intermediate_prices_the_selected_compressed_payload() {
        use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
        use std::sync::Arc;
        use tylertoo_io::{OverviewCompression, OverviewWriteOptions};

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        let batch = RecordBatch::try_from_iter(vec![
            (
                "dropped",
                Arc::new(Int64Array::from_iter_values(0..100)) as ArrayRef,
            ),
            (
                "kept",
                Arc::new(StringArray::from(vec!["x".repeat(1_000); 100])) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut writer = tylertoo_io::overview_writer(
            std::fs::File::create(&input).unwrap(),
            batch.schema(),
            &batch.schema(),
            &OverviewWriteOptions {
                blob_leaves: Vec::new(),
                compression: OverviewCompression::Zstd(1),
                full_column_stats: true,
                geometry_columns: vec![],
                covering_columns: vec![],
                delta_leaves: vec![],
            },
        )
        .unwrap();
        for (offset, len) in [(0, 10), (10, 90)] {
            writer.write(&batch.slice(offset, len)).unwrap();
            writer.flush().unwrap();
        }
        writer.close().unwrap();
        let source = ConvertSource::resolve_path(&input).unwrap();
        source.restrict_columns(vec![1]).unwrap();
        let selection = RowGroupSelection::from_parts(vec![vec![1]]);
        let meta =
            tylertoo_io::read_parquet_metadata(&std::fs::File::open(&input).unwrap()).unwrap();
        let column = meta.row_group(1).column(1);
        let compressed = column.compressed_size() as u64;
        let uncompressed = column.uncompressed_size() as u64;
        assert!(compressed * 2 < uncompressed);
        assert_eq!(
            source
                .selected_column_compression_bytes(Some(&selection), 0)
                .unwrap(),
            (compressed, uncompressed)
        );
        // Dictionary expansion is part of the row price, never the codec ratio.
        assert!(source.selected_column_bytes(Some(&selection), 0).unwrap() > uncompressed);
        let options = ConvertOptions::default();
        let raw = RawSinkSize::from_source(&source, Some(&selection), &options).unwrap();
        let footprint = after(
            &source,
            Some(&selection),
            &options,
            (&dir.path().join("out.parquet"), None),
            &[80, 90],
            1_600,
        );
        let intermediate = footprint
            .components
            .iter()
            .find(|c| c.name == "intermediate overview")
            .unwrap();
        let factor = (2.0 * compressed as f64 / uncompressed as f64).min(1.0);
        assert_eq!(
            intermediate.bytes,
            (90.0 * 1_600.0 * factor).ceil() as u64
                + raw.framing
                + (80 + 90) * PACKED_GEOMETRY_BYTES
        );
    }

    #[test]
    fn a_run_logs_its_footprint_after_pass1() {
        use super::super::convert::{convert_to_overviews_shape, LevelPlan};

        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        let geoms = [
            Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0))),
            Some(geo::Geometry::Point(geo::Point::new(10.0, 20.0))),
        ];
        super::super::testutil::write_input(&input, &geoms, true, None);
        let options = ConvertOptions {
            profile: MemoryProfile::Auto,
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 2,
            },
            ..ConvertOptions::default()
        };
        crate::test_log::take_thread_lines();
        let out = dir.path().join("out.parquet");
        let shape = super::super::stream::FileShape::of(true, 4096);
        convert_to_overviews_shape(&input, out, &options, shape).unwrap();
        if logging {
            let lines = crate::test_log::take_thread_lines();
            let recheck = lines
                .iter()
                .position(|line| line.starts_with("[disk] after pass 1 projected footprint:"))
                .unwrap();
            let footprint = &lines[recheck];
            assert!(footprint.contains("intermediate overview"), "{footprint}");
            assert!(!footprint.contains("output archive"), "{footprint}");
        }
    }

    /// Rolling windows are gone after pass 1 and come back with pass 2's read,
    /// so they count next to what is on disk by then.
    #[cfg(feature = "remote")]
    #[test]
    fn the_rolling_windows_that_pass_2_stages_count() {
        use super::super::convert::LevelPlan;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let geoms = vec![Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0))); 10];
        super::super::testutil::write_input(&input, &geoms, false, None);
        let bytes = std::fs::read(&input).unwrap();
        let (source, _) = crate::input::test_memory_multi_source(vec![("a.parquet", bytes)]);
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 2,
            },
            ..ConvertOptions::default()
        };
        let output = dir.path().join("out.parquet");
        let staged = |window| {
            source.set_rolling_stage_window(window);
            let paths = (output.as_path(), None);
            let footprint = after(&source, None, &options, paths, &[10; 3], 100);
            let part = footprint
                .components
                .into_iter()
                .find(|c| c.name == "staged input");
            part.map(|c| c.phases)
        };
        assert_eq!(staged(None), None);
        let window = source.bytes_to_stage(None).unwrap();
        // The read that writes the file, then the export.
        assert_eq!(staged(Some(1)), Some(vec![window, 0]));
    }

    #[test]
    fn the_footprint_after_pass1_uses_the_kept_rows_and_still_warns_on_a_small_volume() {
        use super::super::convert::LevelPlan;

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        let geoms = vec![Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0))); 10_000];
        super::super::testutil::write_input(&input, &geoms, false, None);
        let source = ConvertSource::resolve_path(&input).unwrap();
        let output = dir.path().join("out.parquet");
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 9,
            },
            spill_dir: Some(dir.path().join("scratch")),
            filter: Some("id < 100".into()),
            ..ConvertOptions::default()
        };
        let before = DiskFootprint::conversion(&source, None, &options, Some(&output)).unwrap();
        // The 100 rows that the filter kept, not the 10,000 of the input.
        let disk = after(&source, None, &options, (&output, None), &[100; 10], 1_600);
        let framing = RawSinkSize::from_source(&source, None, &options)
            .unwrap()
            .framing;
        let kept = part(&disk, "intermediate overview");
        let packed = 10 * 100 * PACKED_GEOMETRY_BYTES;
        assert_eq!(kept, 100 * 1_600 + framing + packed);
        assert_eq!(disk.components[0].dir, dir.path());
        assert!(kept * 4 < part(&before, "intermediate overview"));
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("one".into(), u64::MAX)))
            .is_none());
        let warning = disk
            .warning_with(REMEDIES, |_| Some(("one".into(), 1)))
            .unwrap();
        assert!(warning.contains("after pass 1"), "{warning}");
    }

    #[test]
    fn projected_geometry_uses_the_exposed_schema_index() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        source.restrict_columns(vec![2]).unwrap();
        let disk = DiskFootprint::conversion(
            &source,
            None,
            &ConvertOptions::default(),
            Some(&dir.path().join("out.parquet")),
        )
        .unwrap();
        assert!(part(&disk, "intermediate overview") > 0);
    }

    /// #817 R1: the `tiles` facade sizes the footprint with no selection; a
    /// `--bbox` must still size only the row groups it selects, not the whole
    /// input (a Connecticut bbox over Overture warned of 33 TiB).
    #[test]
    fn unselected_footprint_still_honors_the_bbox() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        let geoms: Vec<_> = (0..100)
            .map(|i| Some(geo::Geometry::Point(geo::Point::new(f64::from(i), 0.0))))
            .collect();
        super::super::testutil::write_input_with_f64_row_groups(
            &input,
            &geoms,
            "v",
            &[0.0; 100],
            Some(10),
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let out = dir.path().join("out.parquet");
        let priced = |bbox| {
            let options = ConvertOptions {
                bbox,
                ..ConvertOptions::default()
            };
            let disk = DiskFootprint::conversion(&source, None, &options, Some(&out)).unwrap();
            part(&disk, "intermediate overview")
        };
        let whole = priced(None);
        let clipped = priced(Some([0.0, -1.0, 5.0, 1.0]));
        assert!(clipped > 0 && clipped * 3 < whole, "{clipped} vs {whole}");
    }

    /// #821: a `--layer-column` run's staged copy of the input is named in
    /// the footprint, in the directory it is staged in.
    #[test]
    fn staged_layers_are_part_of_the_footprint() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        super::super::testutil::write_input(
            &input,
            &[Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0)))],
            false,
            None,
        );
        let source = ConvertSource::resolve_path(&input).unwrap();
        let mut disk = DiskFootprint::default();
        disk.add_staged_layers(
            &source,
            None,
            &ConvertOptions::default(),
            Path::new("/scratch"),
        )
        .unwrap();
        let warning = disk
            .warning_with(super::super::tiles::CLI_REMEDIES, |_| Some(("v".into(), 0)))
            .unwrap();
        assert!(warning.contains("staged layers in /scratch"), "{warning}");
    }

    #[test]
    fn same_volume_components_share_one_margin() {
        let mut disk = DiskFootprint::default();
        disk.add(Path::new("/scratch"), "staged input", 100, false);
        disk.add(Path::new("/scratch"), "export member spill", 200, false);
        disk.add(Path::new("/output"), "intermediate overview", 300, false);
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("one".into(), 630)))
            .is_none());
        let warning = disk
            .warning_with(REMEDIES, |_| Some(("one".into(), 629)))
            .unwrap();
        for name in [
            "staged input",
            "export member spill",
            "intermediate overview",
            "--spill-dir",
            "/output",
        ] {
            assert!(warning.contains(name), "{warning}");
        }
        assert_eq!(warning.matches("may not fit").count(), 1);
    }

    #[test]
    fn the_warning_states_its_sizes_in_gib() {
        const GIB: u64 = 1 << 30;
        let mut disk = DiskFootprint::default();
        disk.add(
            Path::new("/scratch"),
            "export member spill",
            10 * GIB,
            false,
        );
        let warning = disk
            .warning_with(REMEDIES, |_| Some(("one".into(), 4 * GIB)))
            .unwrap();
        assert!(
            warning.contains(
                "need approximately 10.0 GiB; their volume has 4.0 GiB free (6.5 GiB short"
            ),
            "{warning}"
        );
        assert!(
            !warning.contains("filter is applied during the read"),
            "{warning}"
        );
    }

    #[test]
    fn separate_volumes_are_not_summed_and_unknown_probe_is_quiet() {
        let mut disk = DiskFootprint::default();
        disk.add(Path::new("/scratch"), "export member spill", 200, false);
        disk.add(Path::new("/output"), "intermediate overview", 300, false);
        assert!(disk
            .warning_with(REMEDIES, |p| Some((p.display().to_string(), 315)))
            .is_none());
        assert!(disk.warning_with(REMEDIES, |_| None).is_none());
        disk.add(Path::new("/scratch"), "staged input", u64::MAX, false);
        assert!(disk
            .warning_with(REMEDIES, |_| Some(("one".into(), u64::MAX - 1)))
            .is_some());
    }
}
