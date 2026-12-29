use super::*;

// ============================================================================
// Reading + property extraction
// ============================================================================

/// Test-support: the pre-partitioning in-memory reference path — build every
/// member for a fully materialized feature slice at `zoom` (unbounded key
/// range) and encode via the production member machinery.
///
/// #443: resolves `opts.feature_id` directly against `f.props` (there is no
/// Arrow schema on this path), stripping the named property out of the
/// member's tags exactly as the production Arrow path does -- so this
/// exercises the same "moved, not copied" contract with the same error types.
#[cfg(test)]
pub(super) fn test_gzip_cache() -> Arc<TileGzipCache> {
    Arc::new(TileGzipCache::new(8 * 1024 * 1024))
}

/// Test-support: a member as the stores hold it, a run of its own.
#[cfg(test)]
pub(super) fn packed(m: Member) -> Run {
    assert_eq!(m.rank, point_rank(m.seq));
    let grid = plane::lonlat::plane().grid;
    let geom = MemberGeom::clipped(grid, &m.geom);
    let mut run = RunBuilder::default();
    run.push(&NewMember {
        row: 0,
        key: m.key,
        seq: m.seq,
        id: m.id,
        bbox: m.bbox,
        props: m.props.row_bytes(),
        geom: geom.to_store(&[]),
    })
    .unwrap();
    let mut run = run.finish(m.props.names().clone(), grid);
    run.layer = m.layer;
    run
}

/// Test-support: the members of `runs`, unpacked in run order.
#[cfg(test)]
pub(super) fn unpacked(runs: Vec<Run>) -> Vec<Member> {
    (runs.into_iter())
        .flat_map(|run| {
            let all = 0..run.len();
            TileRuns::new(vec![run]).unpack(all).unwrap()
        })
        .collect()
}

#[cfg(test)]
pub(super) fn encode_level_tiles(
    features: &[Feature],
    zoom: u8,
    opts: &ExportOptions,
) -> Result<Vec<EncodedTile>, ExportError> {
    let mut members = Vec::new();
    for (fi, f) in features.iter().enumerate() {
        let seq = fi as u64;
        let id = match &opts.feature_id {
            None => None,
            Some(name) => Some(feature_id::feature_id_from_property(
                find_property_value(&f.props, name),
                name,
                zoom,
                seq,
            )?),
        };
        let props: SharedProps = SharedProps::new(
            f.props
                .iter()
                .filter(|(n, _)| opts.feature_id.as_ref() != Some(n))
                .map(|(n, v)| (Arc::from(n.as_str()), v.clone()))
                .collect(),
        );
        let placed = plane::lonlat::placed(&f.geom);
        for (key, geom) in feature_tile_members(
            &placed,
            zoom,
            opts,
            0,
            u64::MAX,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            members.push(Member {
                key,
                seq,
                rank: point_rank(seq),
                geom,
                props: props.clone(),
                id,
                bbox: GapBox::of(&placed),
                layer: 0,
            });
        }
    }
    // `encode_members` returns gzip-COMPRESSED tile bytes (issue #227 moved
    // compression into the parallel encode section). This helper exists to
    // exercise MVT *encoding*, so decompress each tile back to raw MVT bytes;
    // the assertions in the tests below operate on the uncompressed payload.
    let mut tiles = encode_members(
        &test_gzip_cache(),
        members,
        zoom,
        opts,
        &ExportTimers::default(),
        &crate::diagnostics::Diagnostics::default(),
    )
    .expect("in-memory gzip is infallible");
    // #431: all-dropped carriers hold no tile bytes; the writer skips them too.
    tiles.retain(|t| t.feature_count > 0);
    for t in &mut tiles {
        t.data = crate::compression::decompress_capped(
            &t.data,
            Compression::Gzip,
            crate::compression::MAX_TILE_BYTES,
        )
        .expect("gzip roundtrip of just-compressed tile");
    }
    Ok(tiles)
}

/// Find a named property's value in an unindexed `(name, value)` list, for
/// the [`encode_level_tiles`] test-support path (no Arrow column to read).
#[cfg(test)]
pub(super) fn find_property_value<'a>(
    props: &'a [(String, PropertyValue)],
    name: &str,
) -> Option<&'a PropertyValue> {
    props.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

/// Test-support: read every feature of a level (geometry in lon/lat, and its
/// properties) into memory.
#[cfg(test)]
pub(super) fn read_level_features(
    reader: &OverviewFile,
    level_idx: usize,
) -> Result<Vec<Feature>, ExportError> {
    let plane = FilePlane {
        grid: reader.meta().grid(),
    };
    let mut out = Vec::new();
    let groups = reader.rows_of_groups(level_idx);
    reader.read_rows(level_idx, &groups, None, |batch, _| {
        let schema = batch.schema();
        let geom_idx = batch_geometry_index(batch, Some(reader.geometry_name()))?;
        let geoms = file::unpack(batch.column(geom_idx).as_ref(), 0..batch.num_rows(), plane)?;
        let columns: Vec<(String, Vec<Option<PropertyValue>>)> =
            property_columns(&schema, geom_idx, &PublishedNames::identity())
                .into_iter()
                .map(|(idx, name)| (name, extract_property_column(batch.column(idx))))
                .collect();
        for (row, geom) in geoms.into_iter().enumerate() {
            let geom = geom.map_coords(|c| crate::world::to_lnglat(c).into());
            let props = columns
                .iter()
                .filter_map(|(name, col)| Some((name.clone(), col[row].clone()?)))
                .collect();
            out.push(Feature { geom, props });
        }
        Ok(ReadFlow::Continue)
    })?;
    Ok(out)
}

/// The index of the overview file's geometry column in the file's schema
/// ([`LevelsReader::schema`], which carries the footer's `geo` key).
///
/// Resolved exactly as convert resolves its input and as
/// [`crate::resolved_schema::ResolvedSchema::geometry_name`] resolves the footer for
/// pruning (#518): the `geo` metadata's `primary_column`, then the name
/// heuristic (`geometry`, else the first `geom*`). The overview writer pins
/// `primary_column` to convert's geometry column, so a column named `SHAPE`
/// (an Esri file geodatabase) resolves by name (#675). Choosing by `geoarrow.*`
/// extension type instead would pick the first of several geometry columns
/// in schema order, which is not necessarily the primary one.
#[cfg(test)]
pub(super) fn geometry_index(schema: &Schema) -> Option<usize> {
    crate::resolved_schema::ResolvedSchema::resolve(schema)
        .ok()?
        .geometry_index()
}

/// The index of the geometry column `geometry` ([`geometry_name`]) in a batch
/// read from the overview file.
///
/// [`crate::resolved_schema::ResolvedSchema::geometry_index`] cannot resolve a batch: the Parquet reader builds each
/// batch's schema from its columns alone, so the file's `geo` key, and with
/// it `primary_column`, is gone, and the name heuristic would take an
/// attribute such as `geom_type` over a geometry column named `SHAPE`. Field
/// names survive in every batch, projected ones included.
pub(super) fn batch_geometry_index(
    batch: &RecordBatch,
    geometry: Option<&str>,
) -> Result<usize, ExportError> {
    geometry
        .and_then(|name| batch.schema().index_of(name).ok())
        .ok_or(ExportError::NoGeometryColumn { path: None })
}

/// The MVT property key each overview-file column is published under (#359).
///
/// A source column that collided with a reserved overview column was renamed
/// on the way into the overview GeoParquet (`level` → `level_`, #288), because
/// in *that* file the reserved column is authoritative and both must coexist.
/// The PMTiles export carries no `level` property — it is asserted out of MVT
/// — so by tile-writing time the source name is free again and the reason for
/// the move has lapsed. Publishing the internal name instead hands the caller
/// a property their data never had, and a style keyed on the real name paints
/// nothing, with no error to point at.
///
/// Restoration is conditional, not automatic: a rename is undone only when its
/// source name is not already published by another column. `point_count` and
/// `coalesced_count` *are* real MVT properties in the modes that append them,
/// unless withheld (#379), so a column moved aside from one of those keeps the
/// renamed name — merging two columns into one key would be worse than the
/// wrong name.
///
/// It also carries the *suppressed* columns (#379): the `coalesced_count`
/// provenance counter the converter appends whenever line coalescing is on
/// (the default), when it never left 1 because nothing was merged (a polygon
/// layer through the coalescer, say). A column that is 1 on every row is not
/// a property of the data; in the tiles it is schema noise a style editor
/// shows as a real attribute, and a tag pair per feature. The overview file
/// keeps the column — its validator relies on it — this only decides what
/// the MVT carries. Whether the counter ever exceeded 1 is read from
/// row-group statistics, so the check costs nothing and a file whose stats
/// are missing keeps the column (nothing is known). `point_count` is never
/// withheld: `--cluster` is an explicit opt-in whose documented contract is
/// the column (a style scales symbols by it), and a schema that depends on
/// whether anything happened to cluster would break such styles. Suppression
/// is decided *before* restoration, so a withheld counter's name is free for
/// a source column that was moved aside from it.
#[derive(Debug, Clone, Default)]
pub(super) struct PublishedNames {
    /// Schema field name → published key, for the columns that differ.
    /// Empty for the identity mapping, which is the overwhelmingly common
    /// case (nothing collided).
    pub(super) restored: HashMap<String, String>,
    /// Schema field names that are not exported at all (#379).
    pub(super) suppressed: HashSet<String>,
    /// The geometry column's name ([`geometry_name`]), resolved once from the
    /// file schema for the batches read from it ([`batch_geometry_index`]).
    pub(super) geometry: Option<String>,
    /// The bbox covering column of the file's source geometry, which no read
    /// gives (#401).
    pub(super) covering: Option<String>,
    pub(super) properties: Option<HashSet<usize>>,
    /// The canonical level's index and its own view of the names, which also
    /// withholds the `coalesced_count` counter: that level never coalesces,
    /// so the counter is 1 on every one of its rows by construction (spec
    /// §13.2). Decided from the footer alone, so every build (sharded or
    /// not, at any thread count) withholds it from the same tiles.
    pub(super) canonical: Option<(usize, Box<PublishedNames>)>,
    /// Schema field names written as text (`--string-property`, #942).
    /// Decided once per export from the schema, so a column has the same
    /// type in every tile, level, input partition and shard.
    pub(super) stringified: HashSet<String>,
    /// Per level, the schema field names a `--property-min-zoom` rule
    /// withholds there (#794), and the size in cells of the grid that keeps
    /// one.
    pub(super) min_sizes: Option<(Grid, Vec<HashMap<String, f64>>)>,
    /// Published names of the 64-bit integer properties seen holding a
    /// value past 2^53 (#942), shared by every view and batch of one export,
    /// so the report names each once. Sorted, so the report is too.
    pub(super) wide_columns: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// Whether the tile format keeps negative integers exact to -2^53, as
    /// MLT does, and not only to -2^52 ([`exceeds_exact_double`]).
    pub(super) exact_negatives: bool,
    /// What `--cluster` counts (#992), if it did.
    pub(super) clusters: Option<Arc<ClusterColumns>>,
}

impl PublishedNames {
    /// Every column keeps its schema name.
    #[cfg(test)]
    pub(super) fn identity() -> Self {
        Self::default()
    }

    /// Resolve publication names for `schema` from a file's `renamed_columns`
    /// provenance (output name → source name; see [`Generalization`]), with
    /// `suppressed` the schema columns the export withholds (#379).
    pub(super) fn from_renames(
        renames: &BTreeMap<String, String>,
        schema: &Schema,
        suppressed: HashSet<String>,
    ) -> Self {
        Self {
            restored: crate::resolved_schema::publication_names(schema, renames, &suppressed),
            suppressed,
            geometry: None,
            covering: None,
            properties: None,
            canonical: None,
            stringified: HashSet::new(),
            min_sizes: None,
            wide_columns: Arc::default(),
            exact_negatives: false,
            clusters: None,
        }
    }

    /// Build from an open overview file: suppression of a `coalesced_count`
    /// counter that never left 1 (#379), then the rename mapping from the
    /// footer — in that order, so a withheld counter's name counts as free.
    /// `point_count` is deliberately not considered (see the type doc).
    pub(super) fn from_reader(reader: &OverviewFile) -> Self {
        let meta = reader.meta();
        let mut suppressed = HashSet::new();
        let coalescing = meta
            .generalization
            .as_ref()
            .and_then(|g| g.coalescing.as_ref())
            // The footer names the column, but only the converter's own
            // counter is eligible: a tampered or foreign footer must not be
            // able to withhold a real data column.
            .filter(|c| c.coalesced_count_column == COALESCED_COUNT_COLUMN);
        if let Some(c) = coalescing {
            let column = c.coalesced_count_column.as_str();
            // #541 review: prefer the converter's own record of whether any
            // chain merged, which describes the whole conversion. The
            // row-group statistic only sees the levels this file holds, so a
            // zoom-capped coarse job (whose merges all happen finer than the
            // ceiling) would withhold a column the monolithic build publishes,
            // and the two builds' coarse tiles would differ. A footer
            // without the flag falls back to the statistic.
            let never_merged = match c.merged {
                Some(merged) => !merged,
                None => reader.is_one_everywhere(column),
            };
            if never_merged {
                log::info!(target: LOG_TARGET,
                    "[export] not exporting {column:?}: it is 1 on every row \
                     (no lines were merged), so it says nothing about the data; \
                     the overview file keeps it (#379)"
                );
                suppressed.insert(column.to_string());
            }
        }
        let mut restored = crate::resolved_schema::publication_names(
            reader.schema(),
            reader.resolved_schema().renames(),
            &suppressed,
        );
        // `COL:value` counts follow their column's name.
        let categories = (meta.generalization.as_ref())
            .and_then(|g| g.clustering.as_ref())
            .and_then(|c| c.categories.as_ref());
        if let Some((c, source)) = categories.and_then(|c| Some((c, restored.get(&c.column)?))) {
            let of_source = super::super::level::ClusterCategories {
                column: source.clone(),
                values: Vec::new(),
            };
            for value in &c.values {
                let name = of_source.count_column(value);
                if reader.schema().column_with_name(&name).is_none() {
                    restored.insert(c.count_column(value), name);
                }
            }
        }
        let names = Self {
            restored,
            suppressed,
            geometry: Some(reader.geometry_name().to_owned()),
            covering: (reader.resolved_schema().covering())
                .and_then(|c| c.xmin_path.first().cloned()),
            properties: Some(reader.properties().collect()),
            canonical: None,
            stringified: HashSet::new(),
            min_sizes: None,
            wide_columns: Arc::default(),
            exact_negatives: false,
            clusters: None,
        };
        names
    }

    /// Withhold the converter's `coalesced_count` from the canonical level's
    /// tiles, where it is 1 on every row (#379 scoped per level). The column
    /// stays at the coarser levels whenever any chain merged. A caller who
    /// names the counter in `--include-property` keeps it everywhere; a
    /// `--feature-order` on it is unaffected, since a key missing from every
    /// member of a tile ranks them all equal, as all-1 values did. A capped
    /// coarse job's file (`zoom_ceiling`) holds no canonical level, so it
    /// withholds nothing here.
    pub(super) fn withhold_counter_at_canonical(
        &mut self,
        meta: &LevelsMeta,
        selection: &PropertySelection,
    ) {
        let column = COALESCED_COUNT_COLUMN;
        let coalesced = meta.generalization.as_ref().is_some_and(|g| {
            g.zoom_ceiling.is_none()
                && g.coalescing
                    .as_ref()
                    .is_some_and(|c| c.coalesced_count_column == column)
        });
        let canonical = meta.levels.len() - 1;
        let published = self.publish(column);
        let named = selection
            .include
            .as_ref()
            .is_some_and(|names| names.iter().any(|n| n == published));
        if !coalesced || named || self.is_suppressed(column) {
            return;
        }
        let mut view = self.clone();
        view.suppress(column);
        self.canonical = Some((canonical, Box::new(view)));
    }

    /// The names level `level_idx`'s features are published under.
    pub(super) fn at_level(&self, level_idx: usize) -> &Self {
        match &self.canonical {
            Some((canonical, view)) if *canonical == level_idx => view,
            _ => self,
        }
    }

    /// Apply a caller's property selection (#386) on top of the file-derived
    /// naming: every exportable property whose *published* name the
    /// selection drops is withheld. Names are matched as the tile would
    /// carry them, which is what a style author has in front of them, so a
    /// column restored from a reserved-column rename is addressed by its
    /// restored name. An `include` naming no exportable property is an
    /// error; excluding the `--feature-order` column is too, since the sort
    /// would then have nothing to read.
    ///
    /// An explicit `include` wins over the #379 heuristic: a counter the
    /// file-derived naming withheld because it never left 1 is exported
    /// after all when the caller names it, since the column is plainly in
    /// the file and asking for it is not a typo.
    pub(super) fn with_selection(
        mut self,
        schema: &Schema,
        geom_idx: usize,
        selection: &PropertySelection,
        feature_order: &FeatureOrder,
    ) -> Result<Self, ExportError> {
        if selection.is_identity() {
            return Ok(self);
        }
        if let Some(include) = &selection.include {
            let exported: Vec<String> = property_columns(schema, geom_idx, &self)
                .into_iter()
                .map(|(_, n)| n)
                .collect();
            for name in include {
                if exported.contains(name) {
                    continue;
                }
                // Suppression is keyed by schema name; the include list
                // speaks published names, so map through the rename table.
                let withheld = schema
                    .fields()
                    .iter()
                    .map(|f| f.name())
                    .find(|n| self.is_suppressed(n) && self.publish(n) == name)
                    .cloned();
                if let Some(schema_name) = withheld {
                    self.suppressed.remove(&schema_name);
                }
            }
        }
        let exportable: Vec<(usize, String)> = property_columns(schema, geom_idx, &self);
        let published: Vec<&str> = exportable.iter().map(|(_, n)| n.as_str()).collect();
        if let Some(include) = &selection.include {
            for name in include {
                if !published.contains(&name.as_str()) {
                    // #434: a column that IS in the file but has no MVT
                    // encoding gets its own message; "unknown" would send
                    // the caller looking for a typo that is not there.
                    // Scanned over the same candidates `property_columns`
                    // draws from, so the bbox covering struct (index
                    // metadata, never a property) falls through to its own
                    // check below rather than being called an unencodable
                    // struct.
                    if let Some((_, f)) = candidate_columns(schema, geom_idx, &self)
                        .find(|(_, f)| self.publish(f.name()) == name)
                    {
                        return Err(ExportError::UnsupportedProperty {
                            name: name.clone(),
                            data_type: format!("{:?}", f.data_type()),
                        });
                    }
                    // #401: the covering is in the file but is never a
                    // property; say so, as the convert side does.
                    let geom = schema.fields().get(geom_idx).map(|g| g.name().as_str());
                    if self.covering.as_ref() == Some(name)
                        || schema.fields().iter().any(|f| {
                            f.name() == name
                                && super::super::writer::is_covering_column(f, geom, None)
                        })
                    {
                        return Err(ExportError::CoveringProperty { name: name.clone() });
                    }
                    return Err(ExportError::UnknownProperty {
                        name: name.clone(),
                        available: published
                            .iter()
                            .map(|n| format!("{n:?}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                    });
                }
            }
        }
        if let FeatureOrder::Column { name, .. } = feature_order {
            if published.contains(&name.as_str()) && !selection.keeps(name) {
                return Err(ExportError::PropertyRequiredByKnob {
                    name: name.clone(),
                    knob: "--feature-order".to_string(),
                });
            }
        }
        // Every column the selection can address, exportable or not (#434):
        // excluding a binary column the export would otherwise drop with a
        // warning is a real choice, not a no-op, and silences that warning.
        let dropped: Vec<String> = candidate_columns(schema, geom_idx, &self)
            .filter(|(_, f)| !selection.keeps(self.publish(f.name())))
            .map(|(_, f)| f.name().clone())
            .collect();
        self.suppressed.extend(dropped);
        Ok(self)
    }

    /// Write the properties `names` (published names, as `--include-property`
    /// takes them) as text (#942). Every name must be a property this
    /// export publishes; a column that already reaches the tile as text
    /// (strings, temporals, JSON-encoded nested values) is accepted and
    /// unchanged. A name that only `selection` withholds is reported as
    /// excluded, not as unknown (#949).
    pub(super) fn with_string_properties(
        mut self,
        schema: &Schema,
        geom_idx: usize,
        names: &[String],
        selection: &PropertySelection,
    ) -> Result<Self, ExportError> {
        let columns = self.named_columns(
            (schema, geom_idx),
            names.iter(),
            (selection, "--string-property"),
            |name, available| ExportError::UnknownStringProperty { name, available },
        )?;
        self.stringified.extend(columns);
        Ok(self)
    }

    /// The schema field names of the properties the option `knob` names.
    fn named_columns<'n>(
        &self,
        (schema, geom_idx): (&Schema, usize),
        names: impl Iterator<Item = &'n String>,
        (selection, knob): (&PropertySelection, &str),
        unknown: impl Fn(String, String) -> ExportError,
    ) -> Result<Vec<String>, ExportError> {
        let exported = property_columns(schema, geom_idx, self);
        names
            .map(|name| {
                if let Some((idx, _)) = exported.iter().find(|(_, n)| n == name) {
                    return Ok(schema.field(*idx).name().clone());
                }
                let withheld = |f: &Arc<arrow_schema::Field>| {
                    self.is_suppressed(f.name()) && self.publish(f.name()) == name
                };
                if !selection.keeps(name) && schema.fields().iter().any(withheld) {
                    return Err(ExportError::PropertyRequiredByKnob {
                        name: name.clone(),
                        knob: knob.to_string(),
                    });
                }
                let available: Vec<_> = exported.iter().map(|(_, n)| format!("{n:?}")).collect();
                Err(unknown(name.clone(), available.join(", ")))
            })
            .collect()
    }

    /// The schema field name each `--property-min-zoom` rule applies to.
    pub(super) fn min_zoom_columns(
        &self,
        schema: &Schema,
        geom_idx: usize,
        options: &ExportOptions,
    ) -> Result<Vec<String>, ExportError> {
        self.named_columns(
            (schema, geom_idx),
            options.property_min_zooms.iter().map(|rule| &rule.name),
            (&options.properties, "--property-min-zoom"),
            |name, available| ExportError::UnknownPropertyMinZoom { name, available },
        )
    }

    /// Apply the `--property-min-zoom` rules (#794) at every level coarser
    /// than both the rule's zoom and the archive's finest.
    pub(super) fn set_min_zooms(
        &mut self,
        meta: &LevelsMeta,
        level_zooms: &[u8],
        options: &ExportOptions,
        columns: &[String],
    ) {
        if columns.is_empty() {
            return;
        }
        let grid = meta.grid();
        let top = top_zoom(meta, level_zooms, options);
        let rules = || options.property_min_zooms.iter().zip(columns);
        let sizes = (level_zooms.iter())
            .map(|&z| {
                let pixel = (1u64 << (grid.exponent() - z)) as f64 / NOMINAL_TILE_PIXELS;
                rules()
                    .filter(|(rule, _)| z < rule.zoom && top.is_none_or(|top| z < top))
                    .map(|(rule, column)| {
                        let least = rule.min_px.map_or(f64::INFINITY, |px| px * pixel);
                        (column.clone(), least)
                    })
                    .collect()
            })
            .collect();
        self.min_sizes = Some((grid, sizes));
    }

    /// Whether a schema column is written as text (#942).
    pub(super) fn is_stringified(&self, schema_name: &str) -> bool {
        self.stringified.contains(schema_name)
    }

    /// The properties written as numbers that held an integer past 2^53 in
    /// the batches extracted so far (#942), by published name, sorted.
    pub(super) fn wide_integer_columns(&self) -> Vec<String> {
        self.wide_columns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Whether a schema column is withheld from the tiles entirely.
    pub(super) fn is_suppressed(&self, schema_name: &str) -> bool {
        self.suppressed.contains(schema_name)
    }

    /// Withhold a schema column from the tiles entirely (#443: a
    /// `--feature-id` column is moved to the feature id and must never also
    /// publish as a regular property, so this is applied unconditionally
    /// after resolving it -- regardless of what the ordinary property
    /// selection already decided for that column).
    pub(super) fn suppress(&mut self, schema_name: &str) {
        self.suppressed.insert(schema_name.to_string());
    }

    /// The MVT key for a schema field name.
    pub(super) fn publish<'a>(&'a self, schema_name: &'a str) -> &'a str {
        self.restored
            .get(schema_name)
            .map_or(schema_name, String::as_str)
    }
}

/// The archive's finest zoom, which carries every property (#794). `None` for
/// a file cut at a zoom ceiling, whose levels are all coarser than it.
pub(super) fn top_zoom(
    meta: &LevelsMeta,
    level_zooms: &[u8],
    options: &ExportOptions,
) -> Option<u8> {
    let last = level_zooms.last().copied();
    options.top_zoom.or(last.filter(|_| meta.has_canonical()))
}

/// Log, once per export, the names restored and what `selection` (#386) did to
/// the columns `before` publishes. Apart from the [`PublishedNames`] steps,
/// which also run on an overview that is not written yet ([`check_columns`]).
pub(super) fn log_published_names(
    schema: &Schema,
    geom_idx: usize,
    (before, after): (&PublishedNames, &PublishedNames),
    selection: &PropertySelection,
) {
    for (renamed, source) in &before.restored {
        log::info!(target: LOG_TARGET,
            "[export] publishing overview column {renamed:?} under its \
             source name {source:?} (it was renamed on convert to clear \
             the reserved overview column, #288/#359)"
        );
    }
    if selection.is_identity() {
        return;
    }
    for name in before.suppressed.difference(&after.suppressed) {
        log::info!(target: LOG_TARGET,
            "[export] exporting {name:?} after all: it was withheld \
             (#379) but --include-property names it"
        );
    }
    let candidates: Vec<&str> = candidate_columns(schema, geom_idx, before)
        .map(|(_, f)| before.publish(f.name()))
        .collect();
    for name in &selection.exclude {
        if !candidates.contains(&name.as_str()) {
            log::warn!(target: LOG_TARGET,
                "[export] excluded property {name:?} is not exported by this file anyway"
            );
        }
    }
    let kept: Vec<String> = property_columns(schema, geom_idx, after)
        .into_iter()
        .map(|(_, n)| format!("{n:?}"))
        .collect();
    let restored = before.suppressed.difference(&after.suppressed).count();
    let total = property_columns(schema, geom_idx, before).len() + restored;
    log::info!(target: LOG_TARGET,
        "[export] property selection: keeping {} of {total} ({}), dropping {}",
        kept.len(),
        if kept.is_empty() {
            "none — geometry only".to_string()
        } else {
            kept.join(", ")
        },
        total - kept.len(),
    );
}

/// The `(index, published name)` of every exportable property column:
/// everything that is not the geometry column, not the `level` column, not
/// the geometry's bbox covering struct, and whose type the export can encode
/// ([`is_exportable`]: MVT scalars directly, struct/list/map columns as JSON
/// strings). The index addresses the real schema column; the name is what the
/// tile advertises, which differs when a rename is restored ([`PublishedNames`]).
pub(super) fn property_columns(
    schema: &Schema,
    geom_idx: usize,
    published: &PublishedNames,
) -> Vec<(usize, String)> {
    candidate_columns(schema, geom_idx, published)
        .filter(|&(_, f)| is_exportable(f.data_type()))
        .map(|(i, f)| (i, published.publish(f.name()).to_string()))
        .collect()
}

/// The property columns the export drops because their type has no MVT
/// encoding (#434), in schema order. Everything [`property_columns`] would
/// consider and [`is_exportable`] rejects; a column the selection already
/// withheld is not "dropped", it was asked for, so it is not listed.
pub(super) fn skipped_property_columns(
    schema: &Schema,
    geom_idx: usize,
    published: &PublishedNames,
) -> Vec<SkippedPropertyColumn> {
    candidate_columns(schema, geom_idx, published)
        .filter(|&(_, f)| !is_exportable(f.data_type()))
        .map(|(_, f)| SkippedPropertyColumn {
            name: published.publish(f.name()).to_string(),
            data_type: format!("{:?}", f.data_type()),
        })
        .collect()
}

/// The overview's `input_row` column (#768): the convert's own, by its
/// marker and type. A user column of that name is a property.
pub(super) fn input_row_column(schema: &Schema) -> Option<usize> {
    let i = schema.index_of(INPUT_ROW_COLUMN).ok()?;
    let f = schema.field(i);
    (super::super::levels::is_input_row_column(f) && f.data_type() == &DataType::UInt64)
        .then_some(i)
}

/// Every schema column that is a property candidate: not the geometry, not
/// the `level` or `input_row` column, not a bbox covering struct ([`super::super::writer::is_covering_column`]:
/// index metadata, not user data -- so it is neither exported nor warned
/// about), and not withheld by the selection.
pub(super) fn candidate_columns<'a>(
    schema: &'a Schema,
    geom_idx: usize,
    published: &'a PublishedNames,
) -> impl Iterator<Item = (usize, &'a arrow_schema::Field)> + 'a {
    let geom = schema.fields().get(geom_idx).map(|g| g.name().as_str());
    schema
        .fields()
        .iter()
        .enumerate()
        .filter(move |&(i, f)| {
            published.properties.as_ref().map_or(
                i != geom_idx
                    && !super::super::levels::is_unpublished_column(f)
                    && !super::super::writer::is_covering_column(f, geom, None),
                |indices| indices.contains(&i),
            ) && !published.is_suppressed(f.name())
        })
        .map(|(i, f)| (i, f.as_ref()))
}

/// The columns pass 2 attaches to each member: the exportable properties
/// ([`property_columns`]) and the resolved `--feature-id` column (#443).
pub(super) struct AttrColumns<'a> {
    pub(super) names: PropertyNames,
    /// `(column index, published name)` in schema order.
    pub(super) props: Vec<(usize, Arc<str>)>,
    pub(super) feature_id: Option<&'a ResolvedFeatureId>,
    /// The overview's `input_row` column (#768).
    pub(super) input_row: Option<usize>,
    /// Per entry of `props`: how the column is written (#942).
    text: Vec<TextMode>,
    /// Where a `--property-min-zoom` rule applies (#794): the grid of the
    /// geometry column, and per entry of `props` the size in cells that
    /// keeps it.
    min_sizes: Option<(Grid, Vec<Option<f64>>)>,
    geom_idx: usize,
    wide_columns: Arc<std::sync::Mutex<BTreeSet<String>>>,
    exact_negatives: bool,
}

/// How [`AttrColumns`] hands a property column to the row writer (#942).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextMode {
    /// As read.
    AsIs,
    /// Cast to text (`--string-property` on a numeric or boolean column).
    Cast,
    /// As read, but an integer column written as an MVT int (64-bit, or a
    /// decimal with scale <= 0), checked for values a JavaScript client
    /// cannot read exactly.
    WatchWide,
}

impl<'a> AttrColumns<'a> {
    pub(super) fn new(
        schema: &Schema,
        geom_idx: usize,
        published: &PublishedNames,
        feature_id: Option<&'a ResolvedFeatureId>,
        // The overview's level, not the zoom drawn: a variable-depth tile
        // that stops early stands for the finest level's tiles.
        level_idx: usize,
    ) -> Self {
        let props: Vec<_> = property_columns(schema, geom_idx, published)
            .into_iter()
            .map(|(idx, name)| (idx, Arc::<str>::from(name)))
            .collect();
        let text = props
            .iter()
            .map(|(idx, _)| {
                let field = schema.field(*idx);
                let dt = match field.data_type() {
                    DataType::Dictionary(_, value) => value.as_ref(),
                    dt => dt,
                };
                let already_text =
                    is_string_type(dt) || is_temporal_scalar(dt) || is_json_encoded(dt);
                if published.is_stringified(field.name()) && !already_text {
                    TextMode::Cast
                } else if matches!(
                    dt,
                    DataType::Int64 | DataType::UInt64 | DataType::Decimal128(_, ..=0)
                ) {
                    TextMode::WatchWide
                } else {
                    TextMode::AsIs
                }
            })
            .collect();
        let min_sizes = published.min_sizes.as_ref().map(|(grid, levels)| {
            let least = |(idx, _): &(usize, _)| levels[level_idx].get(schema.field(*idx).name());
            (*grid, props.iter().map(|p| least(p).copied()).collect())
        });
        let names: PropertyNames = props
            .iter()
            .map(|(_, n)| n.clone())
            .collect::<Vec<_>>()
            .into();
        Self {
            props,
            names,
            feature_id,
            input_row: input_row_column(schema),
            text,
            min_sizes,
            geom_idx,
            wide_columns: published.wide_columns.clone(),
            exact_negatives: published.exact_negatives,
        }
    }

    /// Column `idx` as the row writer should see it: cast to text when it
    /// is a `--string-property` (#942). A 64-bit integer column left as a
    /// number is checked once per batch, and one holding a value past 2^53
    /// is recorded in [`PublishedNames::wide_integer_columns`]; the export
    /// reports it once, as a
    /// [`crate::diagnostics::Diagnostic::WideIntegerProperty`].
    fn column(&self, batch: &RecordBatch, k: usize) -> Result<arrow_array::ArrayRef, ExportError> {
        let (idx, name) = &self.props[k];
        let col = batch.column(*idx);
        match self.text[k] {
            TextMode::AsIs => Ok(col.clone()),
            TextMode::Cast => as_text(col),
            TextMode::WatchWide => {
                if exceeds_exact_double(col.as_ref(), self.exact_negatives) {
                    let mut wide = self
                        .wide_columns
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !wide.contains(&**name) {
                        wide.insert(name.to_string());
                    }
                }
                Ok(col.clone())
            }
        }
    }

    /// Per entry of `props`, the rows a rule withholds it from: those whose
    /// size, the diagonal of their box, is below the least the rule keeps.
    fn withheld(
        &self,
        batch: &RecordBatch,
    ) -> Result<Vec<Option<arrow_array::BooleanArray>>, ExportError> {
        let Some((grid, least)) = &self.min_sizes else {
            return Ok(vec![None; self.props.len()]);
        };
        let sizes = if least.iter().flatten().any(|least| least.is_finite()) {
            let packed = batch.column(self.geom_idx).as_binary::<i32>();
            (0..packed.len())
                .map(|i| {
                    let cells = grid.span(packed.value(i)).map_err(file::damaged)?;
                    Ok(cells.map_or(0.0, |[x0, y0, x1, y1]| {
                        libm::hypot((x1 - x0) as f64, (y1 - y0) as f64)
                    }))
                })
                .collect::<Result<Vec<_>, ExportError>>()?
        } else {
            vec![0.0; batch.num_rows()]
        };
        let small = |least: f64| sizes.iter().map(|size| Some(*size < least)).collect();
        Ok(least.iter().map(|least| least.map(small)).collect())
    }

    /// Extract every column of one batch once, for per-row materialization.
    ///
    /// PERF (#803): the batch gets its own copy of the schema table. Cloning
    /// the process-wide `Arc` per row and member would make every pool thread
    /// bump one refcount cache line (~5% more cycles at equal instructions,
    /// #874). `SpillNames` dedupes copies by content. Values are written
    /// directly into rows.
    pub(super) fn extract(&self, batch: &RecordBatch) -> Result<BatchAttributes<'a>, ExportError> {
        Ok(BatchAttributes {
            names: self.names.iter().cloned().collect::<Vec<_>>().into(),
            rows: {
                let cols = (self.withheld(batch)?.iter().enumerate())
                    .map(|(k, withheld)| {
                        let column = self.column(batch, k)?;
                        Ok(match withheld {
                            Some(rows) => arrow_select::nullif::nullif(&column, rows)?,
                            None => column,
                        })
                    })
                    .collect::<Result<Vec<_>, ExportError>>()?;
                packed_props::arrow::extract(cols.iter().map(AsRef::as_ref), batch.num_rows())?
            },
            ids: self.feature_id.map(|fid| {
                let ids = feature_id_values(batch.column(fid.idx))
                    .map(|v| v.into_iter().map(Result::ok).collect())
                    .unwrap_or_default();
                (fid, ids)
            }),
            input_rows: (self.input_row).map(|i| batch.column(i).as_primitive().clone()),
            #[cfg(debug_assertions)]
            read: vec![false; batch.num_rows()],
        })
    }
}

/// `col` as `--string-property` text. A whole float has no fraction, as
/// JavaScript writes it: a cell band's sum is a double, and must read as the
/// integer column the feature zooms write (#953).
pub(super) fn as_text(col: &arrow_array::ArrayRef) -> Result<arrow_array::ArrayRef, ExportError> {
    let text = arrow_cast::cast(col.as_ref(), &DataType::Utf8)?;
    let value_type = match col.data_type() {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    if !value_type.is_floating() {
        return Ok(text);
    }
    let doubles = arrow_cast::cast(col.as_ref(), &DataType::Float64)?;
    let doubles = doubles.as_primitive::<arrow_array::types::Float64Type>();
    let whole = |v: f64| v.fract() == 0.0 && v.abs() < 1e21;
    let written = (doubles.iter().zip(text.as_string::<i32>())).map(|(v, text)| match v {
        Some(v) if whole(v) => Some((v as i128).to_string()),
        _ => text.map(str::to_string),
    });
    Ok(Arc::new(written.collect::<arrow_array::StringArray>()))
}

/// Whether an integer column the encoder writes as an int (64-bit, or a
/// decimal with scale <= 0), plain or dictionary-encoded, holds a value a
/// JavaScript decoder reads as a rounded double: past 2^53, or below -2^52,
/// or below -2^53 with `exact_negatives`. MVT writes a negative int
/// zigzag-encoded, `2|v| - 1`, which the decoder reads as a double before it
/// restores the sign (pbf's `readSVarint`), so it stays exact only to -2^52.
/// A dictionary is judged by its values, which can include entries no row
/// uses: a rare false alarm beats reading the keys.
fn exceeds_exact_double(col: &dyn arrow_array::Array, exact_negatives: bool) -> bool {
    use crate::tile_format::MAX_EXACT_DOUBLE_INTEGER;
    use arrow_arith::aggregate::{max, min};
    use arrow_array::types::{Decimal128Type, Int64Type, UInt64Type};
    let least = -MAX_EXACT_DOUBLE_INTEGER / if exact_negatives { 1 } else { 2 };
    let past = |v: i128| !(least..=MAX_EXACT_DOUBLE_INTEGER).contains(&v);
    if let Some(dict) = col.as_any_dictionary_opt() {
        return exceeds_exact_double(dict.values().as_ref(), exact_negatives);
    }
    if let Some(a) = col.as_primitive_opt::<Int64Type>() {
        return [min(a), max(a)]
            .into_iter()
            .flatten()
            .any(|v| past(v.into()));
    }
    if let Some(a) = col.as_primitive_opt::<UInt64Type>() {
        return max(a).is_some_and(|v| past(v.into()));
    }
    if let DataType::Decimal128(_, scale @ ..=0) = col.data_type() {
        // The value is `raw × 10^-scale`; one too large to scale is wide.
        let unit = 10_i128.checked_pow(u32::from(scale.unsigned_abs()));
        let a = col.as_primitive::<Decimal128Type>();
        return [min(a), max(a)]
            .into_iter()
            .flatten()
            .any(|raw| unit.and_then(|m| raw.checked_mul(m)).is_none_or(past));
    }
    false
}

/// One batch's extracted [`AttrColumns`].
pub(super) struct BatchAttributes<'a> {
    pub(super) names: PropertyNames,
    pub(super) rows: Vec<packed_props::arrow::Row>,
    /// The `--feature-id` column and its per-row ids (`None` = invalid).
    pub(super) ids: Option<(&'a ResolvedFeatureId, Vec<Option<u64>>)>,
    /// The batch's `input_row` column.
    input_rows: Option<arrow_array::UInt64Array>,
    /// Rows [`Self::row`] has already moved out (debug builds only).
    #[cfg(debug_assertions)]
    pub(super) read: Vec<bool>,
}

impl BatchAttributes<'_> {
    /// Row `row`'s [`point_rank`].
    pub(super) fn rank(&self, row: usize) -> u64 {
        point_rank(self.input_row(row))
    }

    /// Row `row`'s input row: the order of a tile's members, and the row its
    /// losses are counted under.
    pub(super) fn input_row(&self, row: usize) -> u64 {
        self.input_rows.as_ref().expect("always read").value(row)
    }

    /// Row `row`'s `--feature-id`, if one is set.
    pub(super) fn id(&self, row: usize) -> Result<Option<u64>, ExportError> {
        Ok(match &self.ids {
            None => None,
            // `validate_feature_id_column` already vouched for every row of
            // the file, so this only fires if the file changed underneath
            // the export.
            Some((fid, ids)) => Some(ids.get(row).copied().flatten().ok_or_else(|| {
                ExportError::Arrow(arrow_schema::ArrowError::InvalidArgumentError(format!(
                    "--feature-id column {:?} holds an invalid value that the up-front check \
                     did not see; was the overview file modified during the export?",
                    fid.name
                )))
            })?),
        })
    }

    /// Row `row`'s properties, to store.
    pub(super) fn row_bytes(&self, row: usize) -> packed_props::RowBytes<'_> {
        #[cfg(test)]
        PROPS_BUILT.with(|n| n.set(n.get() + 1));
        self.rows[row].checked(&self.names)
    }

    /// Row `row`'s properties, shared across its members via `Arc`.
    ///
    /// Moves the already-filled row buffer into immutable shared storage.
    /// Call once per row; debug builds catch a second call.
    pub(super) fn props(&mut self, row: usize) -> SharedProps {
        #[cfg(debug_assertions)]
        assert!(
            !std::mem::replace(&mut self.read[row], true),
            "BatchAttributes::props({row}) read twice: its values were already moved out"
        );
        #[cfg(test)]
        PROPS_BUILT.with(|n| n.set(n.get() + 1));
        std::mem::take(&mut self.rows[row]).finish(self.names.clone())
    }
}

#[cfg(test)]
thread_local! {
    /// Rows whose properties [`BatchAttributes::props`] built on this thread
    /// (test counter).
    pub(super) static PROPS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// MVT-encodable Arrow scalar types.
///
/// MVT's value union is string/float/double/int/uint/bool — it has no temporal
/// type and no decimal. That is a reason to *encode* those, not to drop them:
/// a dropped column is silent data loss, and a time column is usually the axis
/// the map is read along. Temporal types render as ISO 8601 strings (the
/// tippecanoe convention) and decimals as doubles; see
/// [`packed_props::arrow`].
pub(super) fn is_supported_scalar(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
    ) || is_temporal_scalar(dt)
        || matches!(dt, DataType::Decimal128(_, _) | DataType::Decimal256(_, _))
}

/// Arrow types that reach the tile as a JSON string (#434): struct, list,
/// large list, fixed-size list and map columns. tippecanoe does the same for
/// nested GeoJSON attributes -- `stringify_value` in `read_json.cpp` turns
/// any object or array into an `mvt_string` holding its `json_stringify`
/// text -- and it is what the Overture `names` struct and `sources` list
/// need to survive the export at all. The nested leaves are rendered by
/// the direct Arrow writer's scalar rules; a leaf type without one
/// (binary, an unrenderable timezone) renders as JSON `null` rather than
/// dropping the whole column.
/// Whether a (possibly dictionary-encoded) type renders as a JSON string,
/// i.e. can key a JSON object.
pub(in crate::overview) fn is_string_type(dt: &DataType) -> bool {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 => true,
        DataType::Dictionary(_, value) => is_string_type(value),
        _ => false,
    }
}

pub(super) fn is_json_encoded(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Struct(_)
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::FixedSizeList(_, _)
            | DataType::Map(_, _)
    )
}

/// Whether a column of this type is exported as a property: an MVT scalar
/// ([`is_supported_scalar`]), a JSON-encoded nested type
/// ([`is_json_encoded`]), or a dictionary over either (unwrapped on
/// extraction). [`property_columns`], [`field_metadata`] and
/// the direct Arrow writer all gate on this one predicate, so a column
/// advertised in `vector_layers.fields` is always one the tiles can fill.
pub(super) fn is_exportable(dt: &DataType) -> bool {
    match dt {
        DataType::Dictionary(_, value) => is_exportable(value),
        dt => is_supported_scalar(dt) || is_json_encoded(dt),
    }
}

/// The `vector_layers.fields` type name for an exportable column, or `None`
/// for one the export drops.
pub(super) fn field_type_name(dt: &DataType) -> Option<&'static str> {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 => Some("String"),
        DataType::Boolean => Some("Boolean"),
        DataType::Dictionary(_, value) => field_type_name(value),
        // Temporal values reach the tile as ISO 8601 text and nested values
        // as JSON text, so the field must be advertised as what a client
        // will actually read.
        dt if is_temporal_scalar(dt) || is_json_encoded(dt) => Some("String"),
        dt if is_supported_scalar(dt) => Some("Number"),
        _ => None,
    }
}

/// Arrow types rendered as ISO 8601 strings rather than numbers.
///
/// Rendering is delegated to `arrow_cast`'s own formatter, so the text matches
/// what every other Arrow consumer shows for the same value instead of a
/// hand-rolled variant of it.
pub(super) fn is_temporal_scalar(dt: &DataType) -> bool {
    match dt {
        DataType::Date32 | DataType::Date64 | DataType::Time32(_) | DataType::Time64(_) => true,
        // A timezone is only supported if we can render it -- see
        // `utc_equivalent_tz`. Claiming otherwise would advertise the field in
        // `vector_layers.fields` and then emit null for every value, which is
        // worse than dropping the column, because the archive then promises a
        // field that is not on a single feature.
        DataType::Timestamp(_, tz) => tz.as_ref().is_none_or(|tz| utc_equivalent_tz(tz)),
        _ => false,
    }
}

/// Whether a timestamp's timezone is one we can render without a tz database.
///
/// `arrow-array` only understands named zones when its (implicit, undocumented)
/// `chrono-tz` feature is on, which pulls in the whole IANA database; without
/// it `ArrayFormatter::try_new` fails outright for anything but a numeric
/// offset. That matters because parquet's `TIMESTAMP` carries a single
/// `isAdjustedToUTC` bool, which the parquet crate maps to literally
/// `Some("UTC")` -- so the tz-aware case is the COMMON one, not an exotic one,
/// and dropping it would take the time axis with it.
///
/// Every timestamp reaching the export comes from an overview parquet file, so
/// the tz is always `None` or a UTC spelling. Those we normalise to the fixed
/// offset `+00:00`, which arrow renders identically (`...Z`) with no extra
/// dependency. A genuine named zone cannot arrive by that route; if one ever
/// does it is not advertised and not encoded.
pub(super) fn utc_equivalent_tz(tz: &str) -> bool {
    matches!(
        tz.trim(),
        "UTC" | "utc" | "Utc" | "Z" | "z" | "+00:00" | "-00:00" | "00:00"
    )
}

/// The datatype to format a temporal array as: a UTC-equivalent timestamp is
/// restated with a numeric offset so arrow will render it without `chrono-tz`.
pub(super) fn formattable_temporal_type(dt: &DataType) -> DataType {
    match dt {
        DataType::Timestamp(unit, Some(tz)) if utc_equivalent_tz(tz) => {
            DataType::Timestamp(*unit, Some("+00:00".into()))
        }
        other => other.clone(),
    }
}

/// Field-type metadata (`name -> "String"|"Number"|"Boolean"`) for the archive
/// `vector_layers.fields` block.
pub(super) fn field_metadata(
    schema: &Schema,
    geom_idx: Option<usize>,
    published: &PublishedNames,
) -> HashMap<String, String> {
    let geom_idx = geom_idx.unwrap_or(usize::MAX);
    candidate_columns(schema, geom_idx, published)
        .filter_map(|(_, f)| {
            field_type_name(f.data_type()).map(|ty| {
                // #942: a `--string-property` reaches every tile as text.
                let ty = if published.is_stringified(f.name()) {
                    "String"
                } else {
                    ty
                };
                (published.publish(f.name()).to_string(), ty.to_string())
            })
        })
        .collect()
}

/// Extract one Arrow column into per-row optional [`PropertyValue`]s. Null cells
/// and unsupported types yield `None`.
#[cfg(test)]
pub(super) fn extract_property_column(col: &dyn arrow_array::Array) -> Vec<Option<PropertyValue>> {
    let n = col.len();
    macro_rules! prim {
        ($ty:ty, $variant:ident, $cast:ty) => {{
            let a = col.as_primitive::<$ty>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        None
                    } else {
                        Some(PropertyValue::$variant(a.value(i) as $cast))
                    }
                })
                .collect()
        }};
    }
    macro_rules! strcol {
        ($off:ty) => {{
            let a = col.as_string::<$off>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        None
                    } else {
                        Some(PropertyValue::String(a.value(i).to_string()))
                    }
                })
                .collect()
        }};
    }
    match col.data_type() {
        DataType::Utf8 => strcol!(i32),
        DataType::LargeUtf8 => strcol!(i64),
        DataType::Boolean => {
            let a = col.as_boolean();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        None
                    } else {
                        Some(PropertyValue::Bool(a.value(i)))
                    }
                })
                .collect()
        }
        DataType::Int8 => prim!(Int8Type, Int, i64),
        DataType::Int16 => prim!(Int16Type, Int, i64),
        DataType::Int32 => prim!(Int32Type, Int, i64),
        DataType::Int64 => prim!(Int64Type, Int, i64),
        DataType::UInt8 => prim!(UInt8Type, UInt, u64),
        DataType::UInt16 => prim!(UInt16Type, UInt, u64),
        DataType::UInt32 => prim!(UInt32Type, UInt, u64),
        DataType::UInt64 => prim!(UInt64Type, UInt, u64),
        DataType::Float32 => prim!(Float32Type, Float, f32),
        DataType::Float64 => prim!(Float64Type, Double, f64),
        // Decimals are numbers, so scale them out rather than drop the column.
        //
        // An unscaled decimal (scale <= 0) is an integer, and `DECIMAL(38,0)` is
        // a common carrier for IDs and parcel numbers -- routing one through f64
        // would silently round it past 53 bits, turning an ID into a different
        // ID. Those go out as an MVT int when they fit one. Everything else
        // becomes a double, the only MVT numeric wide enough; past 53 bits of
        // significand that loses precision (an `i128 as f64` rounds -- it is far
        // too small to reach infinity), which is the same loss every other f64
        // consumer takes and still beats dropping the value.
        DataType::Decimal128(_, scale) => {
            let a = col.as_primitive::<Decimal128Type>();
            let scale = i32::from(*scale);
            let f = 10f64.powi(scale);
            (0..n)
                .map(|i| {
                    (!a.is_null(i)).then(|| {
                        let raw = a.value(i);
                        let exact = (scale <= 0)
                            .then(|| {
                                10i128
                                    .checked_pow((-scale) as u32)
                                    .and_then(|m| raw.checked_mul(m))
                            })
                            .flatten()
                            .and_then(|v| i64::try_from(v).ok());
                        match exact {
                            Some(v) => PropertyValue::Int(v),
                            None => PropertyValue::Double(raw as f64 / f),
                        }
                    })
                })
                .collect()
        }
        // 256-bit decimals do not fit an i128 fast path, so let arrow render
        // the scaled text and parse that. Slower per value, but this is a rare
        // type and arrow already owns the scaling rules.
        DataType::Decimal256(_, _) => {
            let opts = FormatOptions::default();
            match ArrayFormatter::try_new(col, &opts) {
                Ok(fmt) => (0..n)
                    .map(|i| {
                        // Arrow's decimal display is always `-?\d+(\.\d+)?`, so
                        // the parse does not fail in practice. If it ever did,
                        // drop the value rather than manufacture a NaN: a NaN
                        // encodes into the tile fine but renders any downstream
                        // tile-to-GeoJSON step invalid.
                        (!col.is_null(i))
                            .then(|| fmt.value(i).to_string().parse().ok())
                            .flatten()
                            .map(PropertyValue::Double)
                    })
                    .collect(),
                Err(_) => vec![None; n],
            }
        }
        // MVT has no temporal type. Render with arrow_cast's own formatter so
        // the text matches what every other Arrow consumer shows, instead of
        // dropping the column and taking the time axis with it.
        //
        // DIVERGENCE FROM TIPPECANOE: tippecanoe has no opinion here -- it
        // passes through whatever text its input already held, which for a
        // DuckDB-written parquet is `2026-09-14 12:34:56`. We emit arrow's
        // rendering, `2026-09-14T12:34:56` (or `...Z` when the column is
        // UTC-stamped): ISO 8601, unambiguous about the separator, and
        // identical to what `tylertoo decode` and every other Arrow reader will
        // show for the same value. Only the tz-stamped form carries an offset,
        // so only that one is also RFC 3339. Matching the space form would mean
        // re-implementing arrow's formatter to be less correct.
        //
        // `Date32` renders as `2026-09-14` and `Date64` as `2026-09-14T00:00:00`
        // -- arrow's own distinction, kept deliberately. Truncating `Date64`
        // would discard a time component the type is allowed to carry, and
        // parquet's DATE always decodes to `Date32`, so the split is unreachable
        // from the tiling path anyway.
        dt if is_temporal_scalar(dt) => {
            // Nulls are filtered below, so `FormatOptions`' null rendering is
            // never consulted.
            let opts = FormatOptions::default();
            let retyped: Option<arrow_array::ArrayRef> = match formattable_temporal_type(dt) {
                t if t == *dt => None,
                t => col
                    .to_data()
                    .into_builder()
                    .data_type(t)
                    .build()
                    .ok()
                    .map(arrow_array::make_array),
            };
            let target: &dyn Array = retyped.as_deref().unwrap_or(col);
            let out = match ArrayFormatter::try_new(target, &opts) {
                Ok(fmt) => (0..n)
                    .map(|i| {
                        (!col.is_null(i)).then(|| PropertyValue::String(fmt.value(i).to_string()))
                    })
                    .collect(),
                // Unreachable: `is_temporal_scalar` only admits types arrow can
                // format, and `field_metadata` gates on the same predicate, so
                // an un-formattable column is never selected or advertised.
                Err(e) => {
                    log::warn!(target: LOG_TARGET, "cannot format {dt:?} column as text, dropping it: {e}");
                    vec![None; n]
                }
            };
            out
        }
        // A dictionary is an encoding, not a type: unwrap it to its value
        // type (one `arrow_cast` pass over the batch, cheap) and extract that.
        // `is_exportable` admits a dictionary only over an exportable value
        // type, so the cast cannot land on the fallthrough below.
        DataType::Dictionary(_, value) => match arrow_cast::cast(col, value) {
            Ok(flat) => extract_property_column(flat.as_ref()),
            Err(e) => {
                log::warn!(target: LOG_TARGET,
                    "cannot unwrap {:?} column, dropping it: {e}",
                    col.data_type()
                );
                vec![None; n]
            }
        },
        // #434: nested columns as JSON strings, the tippecanoe convention
        // (see `is_json_encoded`). One string per non-null row; a null row
        // stays null (no property), as for every scalar column.
        dt if is_json_encoded(dt) => json_property_column(col),
        _ => vec![None; n],
    }
}

// ============================================================================
// Nested properties as JSON (#434)
// ============================================================================

/// Render every row of a struct/list/map column as a JSON string.
///
/// The column is first resolved into a [`JsonNode`] tree -- one node per
/// nested Arrow array, with every scalar leaf extracted ONCE for the whole
/// batch through [`extract_property_column`] -- and then each row is written
/// straight into one reusable byte buffer. So the per-row cost is the write
/// itself: no intermediate `serde_json::Value` tree, no per-value
/// formatter, and exactly one `String` allocation per non-null row.
#[cfg(test)]
pub(super) fn json_property_column(col: &dyn Array) -> Vec<Option<PropertyValue>> {
    let node = JsonNode::resolve(col);
    let mut buf = Vec::with_capacity(64);
    (0..col.len())
        .map(|i| {
            if col.is_null(i) {
                return None;
            }
            buf.clear();
            node.write(&mut buf, i);
            // Only `serde_json` and ASCII punctuation ever wrote into `buf`,
            // so it is valid UTF-8; the checked conversion is belt and braces.
            String::from_utf8(buf.clone())
                .ok()
                .map(PropertyValue::String)
        })
        .collect()
}

/// A list or map column's value offsets rebased to its first row, and the
/// span of its child values its rows address. A sliced column (#740's
/// per-chunk extraction) keeps its whole child array, so resolving only the
/// span keeps a chunk's work proportional to its own rows.
#[cfg(test)]
pub(super) fn rebased_offsets<O: arrow_array::OffsetSizeTrait>(
    offsets: &[O],
) -> (Vec<usize>, std::ops::Range<usize>) {
    let first = offsets.first().map_or(0, |o| o.as_usize());
    let last = offsets.last().map_or(first, |o| o.as_usize());
    (
        offsets.iter().map(|o| o.as_usize() - first).collect(),
        first..last,
    )
}

/// One nested Arrow array, ready to be written row by row as JSON.
#[cfg(test)]
pub(super) enum JsonNode {
    /// A scalar leaf, already extracted for the whole array. An unsupported
    /// leaf type extracts to all-`None`, which renders as `null` per value.
    Leaf(Vec<Option<PropertyValue>>),
    /// A struct: its field names and one node per child, indexed by the
    /// same row.
    Struct {
        array: arrow_array::StructArray,
        fields: Vec<(String, JsonNode)>,
    },
    /// A variable-length list: `offsets[i]..offsets[i + 1]` of `values`.
    List {
        offsets: Vec<usize>,
        array: arrow_array::ArrayRef,
        values: Box<JsonNode>,
    },
    /// A map: `offsets[i]..offsets[i + 1]` of `(key, value)` pairs. A
    /// string key TYPE makes a JSON object; any other key type makes an
    /// array of two-element arrays, since JSON object keys can only be
    /// strings. Decided once per column from the type (`string_keys`), so
    /// every row and every batch agree on the shape.
    Map {
        offsets: Vec<usize>,
        array: arrow_array::ArrayRef,
        string_keys: bool,
        keys: Box<JsonNode>,
        values: Box<JsonNode>,
    },
}

#[cfg(test)]
impl JsonNode {
    pub(super) fn resolve(col: &dyn Array) -> Self {
        match col.data_type() {
            DataType::Struct(_) => {
                let array = col.as_struct().clone();
                let fields = array
                    .fields()
                    .iter()
                    .zip(array.columns())
                    .map(|(f, child)| (f.name().clone(), JsonNode::resolve(child.as_ref())))
                    .collect();
                JsonNode::Struct { array, fields }
            }
            DataType::List(_) => {
                let a = col.as_list::<i32>();
                let (offsets, span) = rebased_offsets(a.value_offsets());
                JsonNode::List {
                    offsets,
                    array: arrow_array::make_array(col.to_data()),
                    values: Box::new(JsonNode::resolve(
                        a.values().slice(span.start, span.len()).as_ref(),
                    )),
                }
            }
            DataType::LargeList(_) => {
                let a = col.as_list::<i64>();
                let (offsets, span) = rebased_offsets(a.value_offsets());
                JsonNode::List {
                    offsets,
                    array: arrow_array::make_array(col.to_data()),
                    values: Box::new(JsonNode::resolve(
                        a.values().slice(span.start, span.len()).as_ref(),
                    )),
                }
            }
            DataType::FixedSizeList(_, _) => {
                let a = col.as_fixed_size_list();
                let width = usize::try_from(a.value_length()).unwrap_or(0);
                JsonNode::List {
                    offsets: (0..=a.len()).map(|i| i * width).collect(),
                    array: arrow_array::make_array(col.to_data()),
                    values: Box::new(JsonNode::resolve(a.values().as_ref())),
                }
            }
            DataType::Map(_, _) => {
                let a = col.as_map();
                let (offsets, span) = rebased_offsets(a.value_offsets());
                JsonNode::Map {
                    offsets,
                    array: arrow_array::make_array(col.to_data()),
                    // Decided once from the key TYPE, not from the values:
                    // every row of the batch (and every batch of the column)
                    // then takes the same shape, and a key type with no
                    // rendering (binary) cannot masquerade as strings.
                    string_keys: is_string_type(a.keys().data_type()),
                    keys: Box::new(JsonNode::resolve(
                        a.keys().slice(span.start, span.len()).as_ref(),
                    )),
                    values: Box::new(JsonNode::resolve(
                        a.values().slice(span.start, span.len()).as_ref(),
                    )),
                }
            }
            // Unwrapped HERE, not through the leaf's own dictionary arm: a
            // dictionary over a struct or list must resolve into a nested
            // node, or its values would be JSON-stringified as a column of
            // their own and then embedded as string literals (double-encoded).
            DataType::Dictionary(_, value) => match arrow_cast::cast(col, value) {
                Ok(flat) => JsonNode::resolve(flat.as_ref()),
                Err(_) => JsonNode::Leaf(vec![None; col.len()]),
            },
            _ => JsonNode::Leaf(extract_property_column(col)),
        }
    }

    /// Whether row `i` of this node is null (renders as `null`).
    pub(super) fn is_null(&self, i: usize) -> bool {
        match self {
            JsonNode::Leaf(values) => values.get(i).is_none_or(Option::is_none),
            JsonNode::Struct { array, .. } => array.is_null(i),
            JsonNode::List { array, .. } | JsonNode::Map { array, .. } => array.is_null(i),
        }
    }

    /// Write row `i` as JSON. `serde_json` does every string escape and
    /// number rendering (a non-finite float becomes `null`, as `serde_json`
    /// renders it everywhere); only the punctuation is written by hand.
    pub(super) fn write(&self, out: &mut Vec<u8>, i: usize) {
        if self.is_null(i) {
            out.extend_from_slice(b"null");
            return;
        }
        match self {
            JsonNode::Leaf(values) => {
                // `is_null` above already returned for a `None`.
                let value = values[i].as_ref().expect("checked non-null");
                write_json_scalar(out, value);
            }
            JsonNode::Struct { fields, .. } => {
                out.push(b'{');
                for (k, (name, child)) in fields.iter().enumerate() {
                    if k > 0 {
                        out.push(b',');
                    }
                    write_json_str(out, name);
                    out.push(b':');
                    child.write(out, i);
                }
                out.push(b'}');
            }
            JsonNode::List {
                offsets, values, ..
            } => {
                out.push(b'[');
                for (k, j) in (offsets[i]..offsets[i + 1]).enumerate() {
                    if k > 0 {
                        out.push(b',');
                    }
                    values.write(out, j);
                }
                out.push(b']');
            }
            JsonNode::Map {
                offsets,
                string_keys,
                keys,
                values,
                ..
            } => {
                let string_keys = *string_keys;
                out.push(if string_keys { b'{' } else { b'[' });
                for (k, j) in (offsets[i]..offsets[i + 1]).enumerate() {
                    if k > 0 {
                        out.push(b',');
                    }
                    if string_keys {
                        // Arrow forbids null map keys; if one ever arrives,
                        // a quoted "null" keeps the object valid JSON.
                        if keys.is_null(j) {
                            write_json_str(out, "null");
                        } else {
                            keys.write(out, j);
                        }
                        out.push(b':');
                        values.write(out, j);
                    } else {
                        out.push(b'[');
                        keys.write(out, j);
                        out.push(b',');
                        values.write(out, j);
                        out.push(b']');
                    }
                }
                out.push(if string_keys { b'}' } else { b']' });
            }
        }
    }
}

/// Write one scalar as JSON.
#[cfg(test)]
pub(super) fn write_json_scalar(out: &mut Vec<u8>, value: &PropertyValue) {
    // `serde_json::to_writer` into a `Vec` cannot fail: the writer is
    // infallible and every variant here is serializable.
    let _ = match value {
        PropertyValue::String(s) => serde_json::to_writer(&mut *out, s),
        PropertyValue::Bool(b) => serde_json::to_writer(&mut *out, b),
        PropertyValue::Int(v) => serde_json::to_writer(&mut *out, v),
        PropertyValue::UInt(v) => serde_json::to_writer(&mut *out, v),
        PropertyValue::Float(v) => serde_json::to_writer(&mut *out, v),
        PropertyValue::Double(v) => serde_json::to_writer(&mut *out, v),
    };
}

/// Write one string as a JSON string literal.
pub(super) fn write_json_str(out: &mut Vec<u8>, s: &str) {
    let _ = serde_json::to_writer(&mut *out, s);
}

/// Reproject one EPSG:3857 point (meters) to EPSG:4326 (lon/lat degrees).
#[inline]
pub(crate) fn webmerc_to_lnglat(x: f64, y: f64) -> (f64, f64) {
    let lng = x / WEBMERC_HALF_M * 180.0;
    (lng, crate::world::mercator_lat(y / WEBMERC_HALF_M))
}
