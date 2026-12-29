//! Rules of whole archives: the writer and merge against a map of tiles and a
//! reader written from the PMTiles v3 spec, and what pyramids of the same
//! tiles have in common.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use proptest::sample::select;

use crate::merge::{merge_shards, MergeOptions};
use crate::overview::once_shard_tests::assert_tilestats;
use crate::overview::pass2_tests::{cases, input, zooms, Input};
use crate::overview::tiles::{
    convert_produced_nothing, convert_to_pmtiles, TilesError, TilesInput, TilesOptions,
};
use crate::pmtiles_writer::{tile_id_to_zxy, StreamingPmtilesWriter};
use crate::pyramid::{build_pyramid, Band, PyramidOptions, PyramidReport};
use crate::tile::{TileBounds, TileCoord};
use crate::vector_tile::Tile;
use crate::Compression;

/// An archive as section 3 and 4 of the PMTiles v3 spec read it.
struct Archive {
    bytes: Vec<u8>,
    /// Tile id, run length, length, and offset in the tile data.
    entries: Vec<(u64, u64, u64, u64)>,
    leaves: usize,
}

fn varint(bytes: &mut &[u8]) -> u64 {
    let mut value = 0;
    for shift in (0..).step_by(7) {
        let byte = bytes[0];
        *bytes = &bytes[1..];
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            break;
        }
    }
    value
}

impl Archive {
    fn read(path: &Path) -> Self {
        let mut archive = Self {
            bytes: std::fs::read(path).unwrap(),
            entries: Vec::new(),
            leaves: 0,
        };
        assert_eq!(&archive.bytes[..8], b"PMTiles\x03");
        assert_eq!(archive.bytes[97], 2, "gzipped directories");
        archive.directory(archive.long(8), archive.long(16));
        archive
    }

    /// The little-endian number at byte `at` of the header.
    fn long(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.bytes[at..at + 8].try_into().unwrap())
    }

    fn section(&self, offset: u64, length: u64) -> &[u8] {
        &self.bytes[offset as usize..(offset + length) as usize]
    }

    fn directory(&mut self, offset: u64, length: u64) {
        let plain = crate::compression::decompress(self.section(offset, length), Compression::Gzip);
        let plain = plain.unwrap();
        let mut rest = plain.as_slice();
        let n = varint(&mut rest) as usize;
        let mut column = || (0..n).map(|_| varint(&mut rest)).collect::<Vec<_>>();
        let (deltas, runs, lengths, offsets) = (column(), column(), column(), column());
        assert!(rest.is_empty());
        let (mut id, mut end) = (0, 0);
        for i in 0..n {
            id += deltas[i];
            let offset = match offsets[i] {
                0 => end,
                n => n - 1,
            };
            end = offset + lengths[i];
            if runs[i] == 0 {
                self.leaves += 1;
                let before = self.entries.len();
                self.directory(self.long(40) + offset, lengths[i]);
                assert_eq!(self.entries[before].0, id, "a leaf starts at its entry");
            } else {
                self.entries.push((id, runs[i], lengths[i], offset));
            }
        }
    }

    fn body(&self, &(_, _, length, offset): &(u64, u64, u64, u64)) -> &[u8] {
        self.section(self.long(56) + offset, length)
    }

    fn tiles(&self) -> BTreeMap<u64, &[u8]> {
        let mut tiles = BTreeMap::new();
        for entry in &self.entries {
            for id in entry.0..entry.0 + entry.1 {
                assert_eq!(tiles.insert(id, self.body(entry)), None, "tile {id} twice");
            }
        }
        tiles
    }

    /// The header, the directories and the tiles are those of `want`.
    fn assert_holds(&self, want: &BTreeMap<u64, Vec<u8>>, in_order: bool) {
        let tiles = self.tiles();
        assert!(tiles.keys().eq(want.keys()), "other tiles");
        for (id, body) in want {
            assert!(tiles[id] == body, "tile {id} differs");
        }
        let bodies: HashSet<_> = want.values().collect();
        let mut runs = 0;
        let mut before: Option<(u64, &Vec<u8>)> = None;
        for (&id, body) in want {
            runs += u64::from(before != Some((id.wrapping_sub(1), body)));
            before = Some((id, body));
        }
        let counts = [72, 80, 88].map(|at| self.long(at));
        assert_eq!(counts, [want.len() as u64, runs, bodies.len() as u64]);
        let ids = [want.first_key_value(), want.last_key_value()];
        let zooms = ids.map(|id| id.map_or(0, |(&id, _)| zoom_of(id)));
        assert_eq!(self.bytes[100..102], zooms);

        // Clustered: each entry's body follows the last, or is an earlier one.
        let (mut end, mut seen, mut clustered) = (0, HashSet::new(), true);
        for &(_, _, length, offset) in &self.entries {
            if seen.insert(offset) {
                clustered &= offset == end;
                end = offset + length;
            }
        }
        assert_eq!(self.bytes[96] == 1, clustered);
        assert!(clustered || !in_order);
        let stored: usize = bodies.iter().map(|body| body.len()).sum();
        assert_eq!(self.long(64), stored as u64);
        assert!(
            self.long(8) + self.long(16) <= 16_384,
            "the root is in the first 16 KiB"
        );
        assert!(self.long(40) > 0);
    }
}

fn zoom_of(id: u64) -> u8 {
    let mut first = 0;
    (0..32)
        .find(|z| {
            first += 1u64 << (2 * z);
            id < first
        })
        .unwrap()
}

fn mix(seed: u64, n: u64) -> u64 {
    let mut z = (seed ^ n).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Tiles, the archives they are split into, and how each is written.
#[derive(Debug, Clone)]
struct Model {
    first: u64,
    /// Tiles left out, tiles, and how many bodies they share; `None` when
    /// each has its own.
    stretches: Vec<(u64, u64, Option<u64>)>,
    seed: u64,
    /// Tiles in a row that go to one archive.
    chunk: u64,
    order: Vec<usize>,
    shuffled: bool,
    tail: bool,
    runs: bool,
}

/// A stretch this long has holes, and more entries than a root directory holds.
const SPARSE: u64 = 9000;

fn model() -> impl Strategy<Value = Model> {
    let gap = prop_oneof![3 => 0u64..4, 1 => 0u64..5000];
    let stretch = prop_oneof![
        3 => (1u64..40, prop_oneof![Just(None), (1u64..4).prop_map(Some)]),
        2 => (1u64..3000, Just(Some(1))),
        1 => (SPARSE..SPARSE + 2000, Just(None)),
    ];
    let stretch = (gap, stretch).prop_map(|(gap, (n, bodies))| (gap, n, bodies));
    (
        // At the start of a zoom and in the middle of one.
        select(vec![0, 1, 4, 21, 80, 5461, 5400, 22_369_621, 22_000_000]),
        proptest::collection::vec(stretch, 0..8),
        any::<u64>(),
        select(vec![1, 7, 900]),
        (1usize..6).prop_flat_map(|n| Just((0..n).collect::<Vec<_>>()).prop_shuffle()),
        any::<(bool, bool, bool)>(),
    )
        .prop_map(|(first, stretches, seed, chunk, order, how)| Model {
            first,
            stretches,
            seed,
            chunk,
            order,
            shuffled: how.0,
            tail: how.1,
            runs: how.2,
        })
}

fn features(body: &[u8]) -> usize {
    1 + body.len() % 3
}

impl Model {
    fn tiles(&self) -> BTreeMap<u64, Vec<u8>> {
        let (mut id, mut tiles) = (self.first, BTreeMap::new());
        for (at, &(gap, n, bodies)) in self.stretches.iter().enumerate() {
            id += gap;
            for i in 0..n {
                let which = mix(
                    self.seed,
                    bodies.map_or(id, |of| mix(at as u64 % 3, i) % of),
                );
                let mut body = format!("{which}").repeat(10).into_bytes();
                body.truncate(1 + which as usize % 190);
                tiles.insert(id, body);
                id += if n < SPARSE { 1 } else { 1 + which / 190 % 200 };
            }
        }
        tiles
    }

    fn write(&self, tiles: &BTreeMap<u64, Vec<u8>>, path: &Path) {
        // Runs of one body within a zoom, or single tiles.
        let mut adds: Vec<(u64, u32)> = Vec::new();
        for (&id, body) in tiles {
            match adds.last_mut() {
                Some((first, run))
                    if self.runs
                        && *first + u64::from(*run) == id
                        && tiles[first] == *body
                        && zoom_of(*first) == zoom_of(id) =>
                {
                    *run += 1;
                }
                _ => adds.push((id, 1)),
            }
        }
        if self.shuffled {
            adds.sort_by_key(|add| mix(self.seed, add.0));
        }
        let mut writer = if self.tail {
            StreamingPmtilesWriter::with_tail_layout(path, Compression::Gzip).unwrap()
        } else {
            StreamingPmtilesWriter::new(Compression::Gzip).unwrap()
        };
        writer.set_layer_name("l");
        writer.set_bounds(&TileBounds::new(-10.0, -10.0, 10.0, 10.0));
        for (id, run) in adds {
            let (body, (z, x, y)) = (&tiles[&id], tile_id_to_zxy(id).unwrap());
            let hash = xxhash_rust::xxh3::xxh3_64(body);
            let tile = TileCoord { z, x, y };
            writer
                .add_run_precompressed(tile, run, hash, body, body.len(), features(body))
                .unwrap();
        }
        writer.finalize(path).unwrap();
    }

    fn check(&self) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let tiles = self.tiles();
        self.write(&tiles, &at("whole"));
        let whole = &Archive::read(&at("whole"));
        whole.assert_holds(&tiles, !self.shuffled);

        let mut parts = vec![BTreeMap::new(); self.order.len()];
        for (&id, body) in &tiles {
            let part = mix(self.seed, id / self.chunk) as usize % parts.len();
            parts[part].insert(id, body.clone());
        }
        let paths: Vec<PathBuf> = (self.order.iter())
            .map(|part| {
                let path = at(&part.to_string());
                self.write(&parts[*part], &path);
                path
            })
            .collect();
        merge_shards(&paths, &at("merged"), &MergeOptions::default()).unwrap();
        let merged = Archive::read(&at("merged"));
        merged.assert_holds(&tiles, true);
        for archive in [whole, &merged] {
            let sparse = self.stretches.iter().any(|stretch| stretch.1 >= SPARSE);
            assert!(archive.leaves > 1 || !sparse);
        }

        let metadata = merged.section(merged.long(24), merged.long(32));
        let metadata = crate::compression::decompress(metadata, Compression::Gzip).unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
        let count: usize = tiles.values().map(|body| features(body)).sum();
        let said = metadata["tilestats"]["layers"][0]["count"].as_u64();
        assert_eq!(said.unwrap_or(0), count as u64);
    }
}

/// The layers of a gzipped MVT, as the bytes of their messages.
fn layers(gzip: &[u8]) -> Vec<Vec<u8>> {
    let plain = crate::compression::decompress(gzip, Compression::Gzip).unwrap();
    let (mut rest, mut layers) = (plain.as_slice(), Vec::new());
    while !rest.is_empty() {
        assert_eq!(varint(&mut rest), 0x1a, "a layer");
        let n = varint(&mut rest) as usize;
        layers.push(rest[..n].to_vec());
        rest = &rest[n..];
    }
    layers
}

/// The features of each layer of a gzipped MVT, and the size of the tile.
fn decoded(gzip: &[u8]) -> (BTreeMap<String, Vec<String>>, usize) {
    let plain = crate::compression::decompress(gzip, Compression::Gzip).unwrap();
    let tile: Tile = prost::Message::decode(plain.as_slice()).unwrap();
    let mut layers = BTreeMap::new();
    for layer in tile.layers {
        let features = layer.features.iter().map(|feature| {
            let (pairs, _) = feature.tags.as_chunks::<2>();
            let tags: BTreeMap<_, _> = (pairs.iter())
                .map(|&[k, v]| {
                    let value = format!("{:?}", layer.values[v as usize]);
                    (&layer.keys[k as usize], value)
                })
                .collect();
            format!(
                "{:?} {:?} {tags:?} {:?}",
                feature.id, layer.extent, feature.geometry
            )
        });
        let features = features.collect();
        assert_eq!(layers.insert(layer.name, features), None);
    }
    (layers, plain.len())
}

/// Several sources, each a layer of its own.
#[derive(Debug, Clone)]
struct Sources {
    /// Each with its zooms.
    inputs: Vec<(Input, (u8, u8))>,
    /// Zooms after which the first archive is cut.
    cuts: BTreeSet<u8>,
    raw: Option<usize>,
    gzip: Option<usize>,
}

fn sources() -> impl Strategy<Value = Sources> {
    let zooms = (0u8..3, 0u8..4).prop_map(|(low, more)| (low, low + more));
    (
        proptest::collection::vec((input(10..60), zooms), 1..4),
        proptest::collection::btree_set(0u8..6, 0..4),
        proptest::option::weighted(0.8, 60usize..2500),
        proptest::option::weighted(0.3, 80usize..800),
    )
        .prop_map(|(inputs, cuts, raw, gzip)| Sources {
            inputs,
            cuts,
            raw,
            gzip,
        })
}

impl Sources {
    fn check(&self) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let mut uncapped = TilesOptions::default();
        uncapped.export.tile_size_limit = None;
        uncapped.export.compressed_tile_size_limit = None;
        uncapped.export.size_valve = crate::overview::export::SizeValve::Drop;
        let pyramid = |bands: &[Band], name: &str, raw, gzip| -> PyramidReport {
            let mut options = PyramidOptions {
                export: uncapped.export.clone(),
                allow_missing_zooms: true,
                ..Default::default()
            };
            options.export.tile_size_limit = raw;
            options.export.compressed_tile_size_limit = gzip;
            build_pyramid(bands, &at(name), &options).unwrap()
        };

        let (mut archives, mut files) = (Vec::new(), Vec::new());
        for (i, (input, (low, high))) in self.inputs.iter().enumerate() {
            let layer = format!("layer{i}");
            let home = at(&format!("input{i}"));
            std::fs::create_dir(&home).unwrap();
            let written = input.write(&home);
            let archive = at(&format!("{layer}.pmtiles"));
            let options = TilesOptions {
                convert: zooms(*low, *high),
                layer_name: Some(layer.clone()),
                ..uncapped.clone()
            };
            match convert_to_pmtiles(&TilesInput::Path(written.path), &archive, &options) {
                Err(TilesError::Convert(e)) if convert_produced_nothing(&e) => continue,
                made => drop(made.unwrap()),
            }
            let header = Archive::read(&archive);
            if header.entries.is_empty() {
                continue;
            }
            let (first, last) = (header.bytes[100], header.bytes[101]);
            archives.push(Band::new(archive, layer.clone(), first, last));
            files.push(Band::new(written.whole, layer, *low, *high));
        }
        let Some(source) = archives.first() else {
            return;
        };

        // An archive cut between zooms is put together again.
        let mut slices = vec![source.clone()];
        for &cut in &self.cuts {
            let last = slices.last_mut().unwrap();
            if (last.min_zoom..last.max_zoom).contains(&cut) {
                let mut rest = last.clone();
                (last.max_zoom, rest.min_zoom) = (cut, cut + 1);
                slices.push(rest);
            }
        }
        slices.reverse();
        pyramid(&slices, "sliced", None, None);
        let (whole, sliced) = (Archive::read(&source.input), Archive::read(&at("sliced")));
        assert!(whole.tiles() == sliced.tiles(), "{slices:?}");
        assert_eq!(whole.entries, sliced.entries);
        if slices.len() == 1 {
            assert_tilestats(&at("sliced"));
        }

        // Without a cap a joined tile is its layers, one after the other.
        pyramid(&archives, "joined", None, None);
        let joined = Archive::read(&at("joined"));
        let parts: Vec<_> = archives.iter().map(|b| Archive::read(&b.input)).collect();
        let mut want: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
        for part in &parts {
            for (id, body) in part.tiles() {
                want.entry(id).or_default().extend(layers(body));
            }
        }
        let got = joined.tiles().into_iter().map(|(id, b)| (id, layers(b)));
        assert!(got.collect::<BTreeMap<_, _>>() == want, "the join differs");
        assert_tilestats(&at("joined"));

        // Under a cap it is some of each layer.
        for (bands, archives) in [(&archives, true), (&files, false)] {
            pyramid(bands, "all", None, None);
            let report = pyramid(bands, "capped", self.raw, self.gzip);
            let (all, capped) = (Archive::read(&at("all")), Archive::read(&at("capped")));
            let (all, capped) = (all.tiles(), capped.tiles());
            assert!(all.keys().eq(capped.keys()), "a cap adds or removes tiles");
            let joined = |id: &u64| want[id].len() > 1;
            let mut over = 0;
            for (id, body) in &capped {
                let (all, (some, raw)) = (all[id], decoded(body));
                for (layer, features) in &some {
                    let mut left = decoded(all).0[layer].clone();
                    for feature in features {
                        let at = left.iter().position(|f| f == feature);
                        left.swap_remove(at.unwrap_or_else(|| panic!("new in {layer}: {feature}")));
                    }
                }
                let fits = self.raw.is_none_or(|cap| raw <= cap)
                    && self.gzip.is_none_or(|cap| body.len() <= cap);
                if archives && !joined(id) {
                    assert!(*body == all, "an archive's own tile changed");
                    // A zoom of one archive alone is not looked at.
                    let zoom = zoom_of(*id);
                    let of = |b: &&Band| (b.min_zoom..=b.max_zoom).contains(&zoom);
                    over += usize::from(!fits && bands.iter().filter(of).count() > 1);
                    continue;
                }
                over += usize::from(!fits);
                let count: usize = some.values().map(Vec::len).sum();
                assert!(
                    fits || !archives || count == 1,
                    "{count} features over a cap"
                );
                assert!(!fits || !archives || count > 0);
            }
            let said = report.diagnostics.iter().find_map(|d| match d {
                crate::diagnostics::Diagnostic::TilesOverLimit { count, .. } => Some(*count),
                _ => None,
            });
            assert_eq!(said.unwrap_or(0), over, "tiles over a cap");
            assert_tilestats(&at("capped"));
        }
    }
}

/// The ids in a tile, and whether its extent is wider than the default.
fn ids(gzip: &[u8]) -> (BTreeSet<u64>, bool) {
    let plain = crate::compression::decompress(gzip, Compression::Gzip).unwrap();
    let tile: Tile = prost::Message::decode(plain.as_slice()).unwrap();
    let wide = tile.layers.iter().any(|l| l.extent.unwrap_or(4096) > 4096);
    let features = tile.layers.iter().flat_map(|l| &l.features);
    (features.map(|f| f.id.unwrap()).collect(), wide)
}

/// A tile of the finest zoom is stored as without variable depth, or one tile
/// above it stops there and holds all its features. The stops there were.
fn check_variable_depth(input: &Input, (low, high): (u8, u8), cap: usize) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let written = TilesInput::Path(input.write(dir.path()).path);
    let build = |variable_depth: bool, name: &str| {
        let options = serde_json::json!({
            "min_zoom": low, "max_zoom": high, "feature_id": "id",
            "tile_size_limit": cap, "variable_depth": variable_depth,
        });
        let options = options.as_object().unwrap().clone();
        let options = crate::overview::config::keywords::tiles(options).unwrap();
        convert_to_pmtiles(&written, &at(name), &options)
    };
    match build(false, "full") {
        Err(TilesError::Convert(e)) if convert_produced_nothing(&e) => return 0,
        made => drop(made.unwrap()),
    }
    build(true, "stopped").unwrap();
    let (full, stopped) = (Archive::read(&at("full")), Archive::read(&at("stopped")));
    let of = |archive: &Archive| -> BTreeMap<_, _> {
        let tiles = archive.tiles().into_iter();
        tiles
            .map(|(id, body)| (tile_id_to_zxy(id).unwrap(), body.to_vec()))
            .collect()
    };
    let (full, stopped) = (of(&full), of(&stopped));
    let stops: BTreeMap<_, _> = (stopped.iter())
        .filter(|(&(z, ..), _)| z < high)
        .map(|(&at, body)| (at, ids(body)))
        .filter(|(_, (_, wide))| *wide)
        .collect();
    let above =
        |(z, x, y): (u8, u32, u32)| (1..=z).find_map(|up| stops.get(&(z - up, x >> up, y >> up)));
    for &at in stopped.keys() {
        assert!(above(at).is_none(), "{at:?} is stored under a stop");
    }
    for (&at, body) in full.iter().filter(|(&(z, ..), _)| z == high) {
        match (stopped.get(&at), above(at)) {
            (Some(stored), _) => assert!(stored == body, "{at:?} differs"),
            (None, Some((held, _))) => assert!(ids(body).0.is_subset(held), "{at:?}"),
            (None, None) => panic!("{at:?} is stored nowhere"),
        }
    }
    stops.len()
}

fn depths() -> impl Strategy<Value = (Input, (u8, u8), usize)> {
    let zooms = (0u8..3, 1u8..6).prop_map(|(low, more)| (low, low + more));
    (input(10..60), zooms, 200usize..4000)
}

proptest! {
    #![proptest_config(cases(24))]
    #[test]
    fn archives_hold_the_tiles_they_were_given(model in model()) {
        model.check();
    }
}

proptest! {
    #![proptest_config(cases(8))]
    #[test]
    fn pyramids_hold_the_tiles_of_their_bands(sources in sources()) {
        sources.check();
    }
}

proptest! {
    #![proptest_config(cases(12))]
    #[test]
    fn a_stopped_tile_holds_the_finest_tiles_under_it((input, zooms, cap) in depths()) {
        check_variable_depth(&input, zooms, cap);
    }
}

proptest! {
    #![proptest_config(cases(1500))]
    #[test]
    fn many_archives_hold_the_tiles_they_were_given_slow(model in model()) {
        model.check();
    }
}

proptest! {
    #![proptest_config(cases(400))]
    #[test]
    fn many_pyramids_hold_the_tiles_of_their_bands_slow(sources in sources()) {
        sources.check();
    }
}

proptest! {
    #![proptest_config(cases(300))]
    #[test]
    fn many_stopped_tiles_hold_the_finest_tiles_under_them_slow(
        (input, zooms, cap) in depths(),
    ) {
        check_variable_depth(&input, zooms, cap);
    }
}
