//! Tables of random columns for reader tests.

use std::sync::Arc;

use arrow_array::types::{ArrowDictionaryKeyType, Int16Type, Int8Type, UInt8Type};
use arrow_array::{
    new_null_array, ArrayRef, BooleanArray, DictionaryArray, FixedSizeListArray, Float32Array,
    Int16Array, Int64Array, LargeBinaryArray, LargeListArray, ListArray, PrimitiveArray,
    RecordBatch, StringArray, StructArray,
};
use arrow_buffer::{ArrowNativeType, NullBuffer, OffsetBuffer};
use arrow_schema::{DataType, Field};

/// `SplitMix64`: the whole table follows from one seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// One null in eight, or none at all.
    fn nulls(&mut self, len: usize) -> Option<NullBuffer> {
        (self.below(3) > 0).then(|| (0..len).map(|_| self.below(8) > 0).collect())
    }

    fn data_type(&mut self, depth: usize) -> DataType {
        let item = |t| Arc::new(Field::new_list_field(t, true));
        let dictionary = |key| DataType::Dictionary(Box::new(key), Box::new(DataType::Utf8));
        match self.below(if depth == 0 { 9 } else { 14 }) {
            0 => DataType::Int64,
            1 => DataType::Int16,
            2 => DataType::Float32,
            3 => DataType::Boolean,
            4 => DataType::Utf8,
            5 => DataType::LargeBinary,
            6 => dictionary(DataType::Int8),
            7 => dictionary(DataType::UInt8),
            8 => dictionary(DataType::Int16),
            9 => DataType::Null,
            10 => DataType::LargeList(item(self.data_type(depth - 1))),
            11 => DataType::List(item(self.data_type(depth - 1))),
            12 => DataType::FixedSizeList(item(self.data_type(depth - 1)), 2),
            _ => DataType::Struct(
                ["a", "b"]
                    .map(|name| Field::new(name, self.data_type(depth - 1), true))
                    .to_vec()
                    .into(),
            ),
        }
    }

    fn text(&mut self) -> String {
        let len = self.below(40);
        format!("{:016x}", self.next()).repeat(3)[..len].to_string()
    }

    /// `len` picks from at most 100 values, which any key holds.
    fn dictionary<K: ArrowDictionaryKeyType>(&mut self, len: usize) -> ArrayRef {
        let values: Vec<String> = (0..100).map(|i| format!("{i}{}", self.text())).collect();
        let keys = (0..len).map(|_| K::Native::usize_as(self.below(100)));
        let keys = PrimitiveArray::<K>::new(keys.collect(), self.nulls(len));
        Arc::new(DictionaryArray::new(
            keys,
            Arc::new(StringArray::from(values)),
        ))
    }

    fn column(&mut self, data_type: &DataType, len: usize) -> ArrayRef {
        match data_type {
            DataType::Null => new_null_array(data_type, len),
            DataType::Int64 => {
                let values = (0..len).map(|_| self.next().cast_signed()).collect();
                Arc::new(Int64Array::new(values, self.nulls(len)))
            }
            DataType::Int16 => {
                let values = (0..len).map(|_| self.below(1000) as i16).collect();
                Arc::new(Int16Array::new(values, self.nulls(len)))
            }
            DataType::Float32 => {
                let values = (0..len).map(|_| self.below(1000) as f32).collect();
                Arc::new(Float32Array::new(values, self.nulls(len)))
            }
            DataType::Boolean => {
                let values = (0..len).map(|_| self.below(2) == 0).collect();
                Arc::new(BooleanArray::new(values, self.nulls(len)))
            }
            DataType::Utf8 => {
                let nulls = self.nulls(len);
                let some = |i| nulls.as_ref().is_none_or(|n| n.is_valid(i));
                let values = (0..len).map(|i| some(i).then(|| self.text()));
                Arc::new(values.collect::<StringArray>())
            }
            DataType::LargeBinary => {
                let nulls = self.nulls(len);
                let some = |i| nulls.as_ref().is_none_or(|n| n.is_valid(i));
                let values = (0..len).map(|i| some(i).then(|| self.text().into_bytes()));
                Arc::new(values.collect::<LargeBinaryArray>())
            }
            DataType::Dictionary(key, _) => match **key {
                DataType::Int8 => self.dictionary::<Int8Type>(len),
                DataType::UInt8 => self.dictionary::<UInt8Type>(len),
                _ => self.dictionary::<Int16Type>(len),
            },
            DataType::List(item) => {
                let most = [1, 3, 9][self.below(3)];
                let lengths: Vec<usize> = (0..len).map(|_| self.below(most + 1)).collect();
                let values = self.column(item.data_type(), lengths.iter().sum());
                let offsets = OffsetBuffer::from_lengths(lengths);
                let nulls = self.nulls(len);
                Arc::new(ListArray::new(Arc::clone(item), offsets, values, nulls))
            }
            DataType::LargeList(item) => {
                let lengths: Vec<usize> = (0..len).map(|_| self.below(4)).collect();
                let values = self.column(item.data_type(), lengths.iter().sum());
                let offsets = OffsetBuffer::from_lengths(lengths);
                let nulls = self.nulls(len);
                Arc::new(LargeListArray::new(
                    Arc::clone(item),
                    offsets,
                    values,
                    nulls,
                ))
            }
            DataType::FixedSizeList(item, size) => {
                let values = self.column(item.data_type(), len * *size as usize);
                let nulls = self.nulls(len);
                Arc::new(FixedSizeListArray::new(
                    Arc::clone(item),
                    *size,
                    values,
                    nulls,
                ))
            }
            DataType::Struct(fields) => {
                let columns = fields.iter().map(|f| self.column(f.data_type(), len));
                let columns = columns.collect();
                let nulls = self.nulls(len);
                Arc::new(StructArray::new(fields.clone(), columns, nulls))
            }
            other => unreachable!("{other} is not generated"),
        }
    }
}

/// Batches of `rows` rows each, in one random schema of lists, structs,
/// fixed-size lists, narrow dictionaries, nulls and plain values, after an
/// `id` that counts the rows. Everything follows from `seed`.
pub fn random_table(seed: u64, rows: &[usize]) -> Vec<RecordBatch> {
    let mut random = Random(seed);
    let types: Vec<DataType> = (0..=random.below(4)).map(|_| random.data_type(2)).collect();
    let mut start = 0;
    rows.iter()
        .map(|&len| {
            let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(start..start + len as i64));
            start += len as i64;
            let columns = types.iter().enumerate();
            let columns = columns.map(|(i, t)| (format!("c{i}"), random.column(t, len), true));
            let columns = std::iter::once(("id".to_string(), ids, true)).chain(columns);
            RecordBatch::try_from_iter_with_nullable(columns.collect::<Vec<_>>())
                .expect("columns of one length")
        })
        .collect()
}
