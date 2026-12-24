use std::sync::Arc;

use super::*;
use crate::column::{
    ArrayColumn, BoolColumn, DecimalColumn, DictionaryColumn, DynamicChild, DynamicColumn,
    FixedBinaryColumn, JsonColumn, MapColumn, NothingColumn, PrimitiveColumn, QBitColumn,
    StructuredJson, TupleColumn, Utf8Column, VariantColumn,
};
use crate::ffi::{
    export_batch, export_chunks_to_stream, ArrowArray, ArrowArrayStream, ArrowSchema,
};
use crate::native::encode::{encode_block, encode_block_binary_types, EncodeOptions};

fn utf8_column(values: &[&[u8]]) -> Utf8Column {
    let mut offsets = Vec::with_capacity(values.len() + 1);
    let mut data = Vec::new();
    offsets.push(0i32);
    for v in values {
        data.extend_from_slice(v);
        offsets.push(data.len() as i32);
    }
    Utf8Column::new(offsets, data)
}

/// Verify that `batch` is `ColBatch::default()` and safely passes Arrow C Data
/// FFI export (+ release) and `encode_block`.
fn assert_empty_default_and_ffi_encode_safe(batch: &ColBatch) {
    assert_eq!(batch, &ColBatch::default());
    assert_eq!(batch.num_rows, 0);
    assert_eq!(batch.num_columns(), 0);
    assert_eq!(batch.schema.num_fields(), 0);

    let arc = Arc::new(batch.clone());
    // Safety: zeroed ArrowSchema and ArrowArray are valid writable out-structs,
    // and both release callbacks are invoked below.
    unsafe {
        let mut schema = std::mem::zeroed::<ArrowSchema>();
        let mut array = std::mem::zeroed::<ArrowArray>();
        export_batch(&arc, &mut schema, &mut array).expect("empty batch FFI export");
        assert_eq!(schema.n_children(), 0);
        assert_eq!(array.length(), 0);
        assert_eq!(array.n_children(), 0);
        array.release_if_set();
        schema.release_if_set();
    }

    let encoded = encode_block(batch, &EncodeOptions::default()).expect("empty batch encode");
    assert_eq!(encoded, [0x00, 0x00]);
}

#[test]
fn reuses_scalar_string_bool_fixed_decimal_and_nothing_buffers() {
    let make_batch = |rows: usize, seed: i64| -> ColBatch {
        let fields = vec![
            Field {
                name: "i64".into(),
                ch_type: ChType::Int64,
            },
            Field {
                name: "ni64".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Int64)),
            },
            Field {
                name: "bf16".into(),
                ch_type: ChType::BFloat16,
            },
            Field {
                name: "flag".into(),
                ch_type: ChType::Bool,
            },
            Field {
                name: "nflag".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Bool)),
            },
            Field {
                name: "void".into(),
                ch_type: ChType::Nothing,
            },
            Field {
                name: "nvoid".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Nothing)),
            },
            Field {
                name: "text".into(),
                ch_type: ChType::String,
            },
            Field {
                name: "ntext".into(),
                ch_type: ChType::Nullable(Box::new(ChType::String)),
            },
            Field {
                name: "fs".into(),
                ch_type: ChType::FixedString(4),
            },
            Field {
                name: "id".into(),
                ch_type: ChType::Uuid,
            },
            Field {
                name: "wide".into(),
                ch_type: ChType::UInt256,
            },
            Field {
                name: "dec".into(),
                ch_type: ChType::Decimal {
                    precision: 18,
                    scale: 4,
                    bits: 64,
                },
            },
        ];

        let null_bytes: Vec<u8> = (0..rows).map(|r| u8::from(r % 3 == 1)).collect();
        let bm = Bitmap::from_ch_null_map(&null_bytes);

        let i64_vals: Vec<i64> = (0..rows).map(|r| seed + r as i64).collect();
        let bf16_vals: Vec<[u8; 2]> = (0..rows).map(|r| [(r & 0xFF) as u8, 0x3f]).collect();
        let bool_wire: Vec<u8> = (0..rows).map(|r| u8::from(r % 2 == 0)).collect();

        let mut str_offsets = Vec::with_capacity(rows + 1);
        let mut str_data = Vec::new();
        str_offsets.push(0);
        for r in 0..rows {
            let s = format!("user_{}", seed + r as i64);
            str_data.extend_from_slice(s.as_bytes());
            str_offsets.push(str_data.len() as i32);
        }

        let mut fs_data = Vec::with_capacity(rows * 4);
        let mut uuid_data = Vec::with_capacity(rows * 16);
        let mut wide_data = Vec::with_capacity(rows * 32);
        let mut dec_data = Vec::with_capacity(rows * 8);
        for r in 0..rows {
            let b = (r & 0xFF) as u8;
            fs_data.extend_from_slice(&[b, b.wrapping_add(1), 13, 79]);
            uuid_data.extend_from_slice(&w16(b));
            wide_data.extend_from_slice(&w32(b));
            dec_data.extend_from_slice(&((seed + r as i64) * 10_000).to_le_bytes());
        }

        let columns = vec![
            Column::Int64(PrimitiveColumn::new(i64_vals.clone())),
            Column::Int64(PrimitiveColumn::new_nullable(i64_vals, bm.clone())),
            Column::BFloat16(PrimitiveColumn::new(bf16_vals)),
            Column::Bool(BoolColumn::from_wire_bytes(&bool_wire)),
            Column::Bool(BoolColumn::from_wire_bytes_nullable(&bool_wire, bm.clone())),
            Column::Nothing(NothingColumn::new(rows)),
            Column::Nothing(NothingColumn::new_nullable(rows, bm.clone())),
            Column::Utf8(Utf8Column::new(str_offsets.clone(), str_data.clone())),
            Column::Utf8(Utf8Column::new_nullable(str_offsets, str_data, bm)),
            Column::FixedBinary(FixedBinaryColumn::new(fs_data, 4)),
            Column::Uuid(FixedBinaryColumn::new(uuid_data, 16)),
            Column::UInt256(FixedBinaryColumn::new(wide_data, 32)),
            Column::Decimal(DecimalColumn::new(dec_data, 8, 18, 4)),
        ];
        ColBatch::new(Schema::new(fields), columns, rows)
    };

    let b64 = make_batch(64, 13);
    let b0 = make_batch(0, 0);
    let b13 = make_batch(13, 79);

    let mut wire = Vec::new();
    for b in [&b64, &b0, &b13] {
        wire.extend(encode_block(b, &EncodeOptions::default()).unwrap());
    }

    let opts = DecodeOptions::default();
    let mut reader = ByteReader::new(&wire);
    let mut ref_reader = ByteReader::new(&wire);
    let mut batch = ColBatch::default();

    // Block 1: 64 rows.
    assert!(decode_next_block_into(&mut reader, &opts, &mut batch).unwrap());
    let expected_64 = decode_next_block(&mut ref_reader, &opts).unwrap().unwrap();
    assert_eq!(batch, expected_64);

    let fields_ptr = batch.schema.fields.as_ptr();
    let cols_ptr = batch.columns.as_ptr();
    let name0_ptr = batch.schema.fields[0].name.as_ptr();
    let i64_ptr = match batch.column(0) {
        Column::Int64(c) => c.values.as_ptr(),
        _ => panic!("expected Int64"),
    };
    let (ni64_ptr, ni64_bm_ptr) = match batch.column(1) {
        Column::Int64(c) => (
            c.values.as_ptr(),
            c.validity.as_ref().unwrap().as_bytes().as_ptr(),
        ),
        _ => panic!("expected Nullable Int64"),
    };
    let (str_off_ptr, str_data_ptr) = match batch.column(7) {
        Column::Utf8(c) => (c.offsets.as_ptr(), c.data.as_ptr()),
        _ => panic!("expected Utf8"),
    };

    // Block 2: 0 rows (clears lengths while keeping capacities).
    assert!(decode_next_block_into(&mut reader, &opts, &mut batch).unwrap());
    let expected_0 = decode_next_block(&mut ref_reader, &opts).unwrap().unwrap();
    assert_eq!(batch, expected_0);
    assert_eq!(batch.schema.fields.as_ptr(), fields_ptr);
    assert_eq!(batch.columns.as_ptr(), cols_ptr);
    assert_eq!(batch.schema.fields[0].name.as_ptr(), name0_ptr);
    match batch.column(0) {
        Column::Int64(c) => assert!(c.values.capacity() >= 64),
        _ => panic!("expected Int64"),
    }

    // Block 3: 13 rows (reuses exact allocations from the 64-row block).
    assert!(decode_next_block_into(&mut reader, &opts, &mut batch).unwrap());
    let expected_13 = decode_next_block(&mut ref_reader, &opts).unwrap().unwrap();
    assert_eq!(batch, expected_13);
    assert_eq!(batch.schema.fields.as_ptr(), fields_ptr);
    assert_eq!(batch.columns.as_ptr(), cols_ptr);
    assert_eq!(batch.schema.fields[0].name.as_ptr(), name0_ptr);
    match batch.column(0) {
        Column::Int64(c) => assert_eq!(c.values.as_ptr(), i64_ptr),
        _ => panic!("expected Int64"),
    }
    match batch.column(1) {
        Column::Int64(c) => {
            assert_eq!(c.values.as_ptr(), ni64_ptr);
            assert_eq!(
                c.validity.as_ref().unwrap().as_bytes().as_ptr(),
                ni64_bm_ptr
            );
        }
        _ => panic!("expected Nullable Int64"),
    }
    match batch.column(7) {
        Column::Utf8(c) => {
            assert_eq!(c.offsets.as_ptr(), str_off_ptr);
            assert_eq!(c.data.as_ptr(), str_data_ptr);
        }
        _ => panic!("expected Utf8"),
    }

    // Clean EOF leaves `batch` intact.
    assert!(!decode_next_block_into(&mut reader, &opts, &mut batch).unwrap());
    assert_eq!(batch, expected_13);

    // Decimal metadata (width, precision, scale) updates cleanly on reuse.
    let dec32_block = BlockBuilder::new()
        .header(1, 2)
        .column_header("dec", "Decimal(9, 2)")
        .decimal_data(&[&1300i32.to_le_bytes(), &7900i32.to_le_bytes()], 4)
        .build();
    let mut dec_batch = ColBatch::new(
        Schema::new(vec![Field {
            name: "dec".into(),
            ch_type: ChType::Decimal {
                precision: 18,
                scale: 4,
                bits: 64,
            },
        }]),
        vec![Column::Decimal(DecimalColumn::new(vec![0u8; 64], 8, 18, 4))],
        8,
    );
    let dec_ptr = match dec_batch.column(0) {
        Column::Decimal(c) => c.data.as_ptr(),
        _ => panic!("expected Decimal"),
    };
    assert!(
        decode_next_block_into(&mut ByteReader::new(&dec32_block), &opts, &mut dec_batch).unwrap()
    );
    match dec_batch.column(0) {
        Column::Decimal(c) => {
            assert_eq!(c.data.as_ptr(), dec_ptr);
            assert_eq!(c.width, 4);
            assert_eq!(c.precision, 9);
            assert_eq!(c.scale, 2);
            assert_eq!(c.len(), 2);
        }
        _ => panic!("expected Decimal"),
    }
}

#[test]
fn low_cardinality_direct_bitmap_packing_all_widths_and_row_counts() {
    let dictionary = ["", "user_1", "user_2", "user_3"];
    let opts = DecodeOptions::default();

    for nullable in [false, true] {
        let type_name = if nullable {
            "LowCardinality(Nullable(String))"
        } else {
            "LowCardinality(String)"
        };
        let mut reused = ColBatch::default();

        for width in [1usize, 2, 4, 8] {
            for row_count in [0usize, 1, 7, 8, 9] {
                let mut builder = BlockBuilder::new()
                    .header(1, row_count)
                    .column_header("lc", type_name);
                let indices: Vec<u64> = (0..row_count)
                    .map(|r| {
                        if nullable && r % 3 == 1 {
                            0
                        } else {
                            ((r % 3) + 1) as u64
                        }
                    })
                    .collect();
                if row_count > 0 {
                    builder = builder.low_cardinality_string(&dictionary, &indices, width);
                }
                let wire = builder.build();

                let fresh = decode_next_block(&mut ByteReader::new(&wire), &opts)
                    .unwrap()
                    .unwrap();
                assert!(
                    decode_next_block_into(&mut ByteReader::new(&wire), &opts, &mut reused)
                        .unwrap()
                );
                assert_eq!(
                    reused, fresh,
                    "nullable={nullable}, width={width}, rows={row_count}"
                );

                let Column::Dictionary(dict) = reused.column(0) else {
                    panic!("expected Dictionary");
                };
                assert_eq!(dict.len(), row_count);
                if nullable {
                    let bm = dict.validity.as_ref().expect("nullable LC validity");
                    assert_eq!(bm.len(), row_count);
                    // Unused trailing bits in the final bitmap byte must stay 0.
                    let rem = row_count % 8;
                    if rem > 0 {
                        let mask = (1u8 << rem) - 1;
                        let last = *bm.as_bytes().last().unwrap();
                        assert_eq!(
                            last & !mask,
                            0,
                            "trailing bits not cleared for rows={row_count}"
                        );
                    }
                    for (r, &raw_idx) in indices.iter().enumerate() {
                        assert_eq!(bm.is_valid(r), raw_idx != 0);
                        if raw_idx == 0 {
                            assert_eq!(dict.indices[r], 0);
                        } else {
                            assert_eq!(dict.indices[r], raw_idx as i32);
                        }
                    }
                } else {
                    assert!(dict.validity.is_none());
                }
            }
        }
    }
}

#[test]
fn nested_containers_and_empty_lc_gate_reuse_buffers() {
    let schema = Schema::new(vec![
        Field {
            name: "arr_lc".into(),
            ch_type: ChType::Array(Box::new(ChType::LowCardinality(Box::new(
                ChType::Nullable(Box::new(ChType::String)),
            )))),
        },
        Field {
            name: "tup".into(),
            ch_type: ChType::Nullable(Box::new(ChType::Tuple(vec![
                (Some("id".into()), ChType::Int64),
                (Some("tag".into()), ChType::String),
            ]))),
        },
        Field {
            name: "unit".into(),
            ch_type: ChType::Tuple(Vec::new()),
        },
        Field {
            name: "kv".into(),
            ch_type: ChType::Map(
                Box::new(ChType::LowCardinality(Box::new(ChType::String))),
                Box::new(ChType::Array(Box::new(ChType::Int32))),
            ),
        },
    ]);

    // Block 1: populated nested containers.
    let dict_nullable = Column::Utf8(utf8_column(&[b"", b"user_1", b"user_2"]));
    let lc_populated = Column::Dictionary(DictionaryColumn::new_nullable(
        vec![1, 0, 2, 1],
        dict_nullable,
        Bitmap::from_ch_null_map(&[0, 1, 0, 0]),
    ));
    let map_keys = Column::Dictionary(DictionaryColumn::new(
        vec![1, 2],
        Column::Utf8(utf8_column(&[b"", b"k1", b"k2"])),
    ));
    let map_vals = Column::Array(ArrayColumn::new(
        vec![0, 2, 3],
        Column::Int32(PrimitiveColumn::new(vec![13, 79, 105])),
    ));
    let b1 = ColBatch::new(
        schema.clone(),
        vec![
            Column::Array(ArrayColumn::new(vec![0, 2, 4], lc_populated)),
            Column::Tuple(TupleColumn::new_nullable(
                vec![
                    Column::Int64(PrimitiveColumn::new(vec![13, 79])),
                    Column::Utf8(utf8_column(&[b"user_1", b"user_2"])),
                ],
                2,
                Bitmap::from_ch_null_map(&[0, 1]),
            )),
            Column::Tuple(TupleColumn::new(Vec::new(), 2)),
            Column::Map(MapColumn::new(
                vec![0, 1, 2],
                Column::Tuple(TupleColumn::new(vec![map_keys, map_vals], 2)),
            )),
        ],
        2,
    );

    // Block 2: 2 outer rows where all arrays and maps are empty, exercising the
    // nested LowCardinality `num_rows == 0` early-return gate!
    let lc_empty = Column::Dictionary(DictionaryColumn::new_nullable(
        Vec::new(),
        Column::Utf8(Utf8Column::new(vec![0], Vec::new())),
        Bitmap::from_ch_null_map(&[]),
    ));
    let empty_map_keys = Column::Dictionary(DictionaryColumn::new(
        Vec::new(),
        Column::Utf8(Utf8Column::new(vec![0], Vec::new())),
    ));
    let empty_map_vals = Column::Array(ArrayColumn::new(
        vec![0],
        Column::Int32(PrimitiveColumn::new(Vec::new())),
    ));
    let b2 = ColBatch::new(
        schema.clone(),
        vec![
            Column::Array(ArrayColumn::new(vec![0, 0, 0], lc_empty.clone())),
            Column::Tuple(TupleColumn::new_nullable(
                vec![
                    Column::Int64(PrimitiveColumn::new(vec![17, 23])),
                    Column::Utf8(utf8_column(&[b"a", b"b"])),
                ],
                2,
                Bitmap::from_ch_null_map(&[0, 0]),
            )),
            Column::Tuple(TupleColumn::new(Vec::new(), 2)),
            Column::Map(MapColumn::new(
                vec![0, 0, 0],
                Column::Tuple(TupleColumn::new(
                    vec![empty_map_keys.clone(), empty_map_vals.clone()],
                    0,
                )),
            )),
        ],
        2,
    );

    // Block 3: 0 outer rows.
    let b3 = ColBatch::new(
        schema,
        vec![
            Column::Array(ArrayColumn::new(vec![0], lc_empty)),
            Column::Tuple(TupleColumn::new_nullable(
                vec![
                    Column::Int64(PrimitiveColumn::new(Vec::new())),
                    Column::Utf8(Utf8Column::new(vec![0], Vec::new())),
                ],
                0,
                Bitmap::from_ch_null_map(&[]),
            )),
            Column::Tuple(TupleColumn::new(Vec::new(), 0)),
            Column::Map(MapColumn::new(
                vec![0],
                Column::Tuple(TupleColumn::new(vec![empty_map_keys, empty_map_vals], 0)),
            )),
        ],
        0,
    );

    let mut wire = Vec::new();
    for b in [&b1, &b2, &b3, &b1] {
        wire.extend(encode_block(b, &EncodeOptions::default()).unwrap());
    }

    let opts = DecodeOptions::default();
    let mut reader = ByteReader::new(&wire);
    let mut ref_reader = ByteReader::new(&wire);
    let mut reused = ColBatch::default();

    assert!(decode_next_block_into(&mut reader, &opts, &mut reused).unwrap());
    assert_eq!(
        reused,
        decode_next_block(&mut ref_reader, &opts).unwrap().unwrap()
    );
    let lc_indices_cap = match reused.column(0) {
        Column::Array(arr) => match arr.values.as_ref() {
            Column::Dictionary(d) => d.indices.capacity(),
            _ => panic!("expected Dictionary"),
        },
        _ => panic!("expected Array"),
    };
    assert!(lc_indices_cap >= 4);

    // Block 2 (empty inner runs): nested LC capacities survive!
    assert!(decode_next_block_into(&mut reader, &opts, &mut reused).unwrap());
    assert_eq!(
        reused,
        decode_next_block(&mut ref_reader, &opts).unwrap().unwrap()
    );
    match reused.column(0) {
        Column::Array(arr) => match arr.values.as_ref() {
            Column::Dictionary(d) => assert_eq!(d.indices.capacity(), lc_indices_cap),
            _ => panic!("expected Dictionary"),
        },
        _ => panic!("expected Array"),
    }

    // Block 3 (0 rows) and Block 4 (populated again).
    for _ in 0..2 {
        assert!(decode_next_block_into(&mut reader, &opts, &mut reused).unwrap());
        assert_eq!(
            reused,
            decode_next_block(&mut ref_reader, &opts).unwrap().unwrap()
        );
    }
    assert!(!decode_next_block_into(&mut reader, &opts, &mut reused).unwrap());
}

#[test]
fn schema_transitions_nullable_names_types_counts_and_variant_order() {
    let opts = DecodeOptions::default();
    let mut batch = ColBatch::default();

    // 1. Nullable(Int64) -> Int64 -> Nullable(Int64) -> 0-row Int64 -> 0-row Nullable(Int64).
    let nullable_block = BlockBuilder::new()
        .header(1, 4)
        .column_header("x", "Nullable(Int64)")
        .null_map(&[false, true, false, false])
        .int64_data(&[13, 0, 79, 101])
        .build();
    let plain_block = BlockBuilder::new()
        .header(1, 3)
        .column_header("x", "Int64")
        .int64_data(&[17, 23, 29])
        .build();
    let zero_plain = BlockBuilder::new()
        .header(1, 0)
        .column_header("x", "Int64")
        .build();
    let zero_nullable = BlockBuilder::new()
        .header(1, 0)
        .column_header("x", "Nullable(Int64)")
        .build();

    assert!(
        decode_next_block_into(&mut ByteReader::new(&nullable_block), &opts, &mut batch).unwrap()
    );
    let ptr = match batch.column(0) {
        Column::Int64(c) => {
            assert!(c.validity.is_some());
            c.values.as_ptr()
        }
        _ => panic!("expected Int64"),
    };

    assert!(decode_next_block_into(&mut ByteReader::new(&plain_block), &opts, &mut batch).unwrap());
    match batch.column(0) {
        Column::Int64(c) => {
            assert!(c.validity.is_none());
            assert_eq!(c.values.as_ptr(), ptr);
            assert_eq!(c.values, vec![17, 23, 29]);
        }
        _ => panic!("expected Int64"),
    }

    assert!(
        decode_next_block_into(&mut ByteReader::new(&nullable_block), &opts, &mut batch).unwrap()
    );
    match batch.column(0) {
        Column::Int64(c) => {
            assert_eq!(c.null_count(), 1);
            assert_eq!(c.values.as_ptr(), ptr);
        }
        _ => panic!("expected Int64"),
    }

    assert!(decode_next_block_into(&mut ByteReader::new(&zero_plain), &opts, &mut batch).unwrap());
    assert!(batch.column(0).validity().is_none());
    assert!(
        decode_next_block_into(&mut ByteReader::new(&zero_nullable), &opts, &mut batch).unwrap()
    );
    assert!(batch.column(0).validity().is_some());

    // 2. Non-canonical whitespace in header (" Int64 "), changed column name,
    // changed type, growing column count (1 -> 3), shrinking column count (3 -> 1).
    let padded_type = BlockBuilder::new()
        .header(1, 2)
        .column_header("x", " Int64 ")
        .int64_data(&[13, 79])
        .build();
    assert!(decode_next_block_into(&mut ByteReader::new(&padded_type), &opts, &mut batch).unwrap());
    assert_eq!(batch.schema.fields[0].ch_type, ChType::Int64);

    let three_cols = BlockBuilder::new()
        .header(3, 2)
        .column_header("renamed", "String")
        .string_data(&["user_1", "user_2"])
        .column_header("ts", "DateTime('UTC')")
        .uint32_data(&[1_700_000_013, 1_700_000_079])
        .column_header("b", "Bool")
        .raw_bytes(&[1, 0])
        .build();
    assert!(decode_next_block_into(&mut ByteReader::new(&three_cols), &opts, &mut batch).unwrap());
    assert_eq!(
        batch,
        decode_next_block(&mut ByteReader::new(&three_cols), &opts)
            .unwrap()
            .unwrap()
    );

    assert!(decode_next_block_into(&mut ByteReader::new(&plain_block), &opts, &mut batch).unwrap());
    assert_eq!(batch.num_columns(), 1);
    assert_eq!(batch.schema.num_fields(), 1);

    // 3. Reordered Variant members in text and binary-type modes!
    let v_ab = ColBatch::new(
        Schema::new(vec![Field {
            name: "v".into(),
            ch_type: ChType::Variant(vec![ChType::UInt64, ChType::String]),
        }]),
        vec![Column::Variant(
            VariantColumn::try_new(
                &[0, 1, 255],
                vec![
                    Column::UInt64(PrimitiveColumn::new(vec![79])),
                    Column::Utf8(utf8_column(&[b"user_1"])),
                ],
            )
            .unwrap(),
        )],
        3,
    );
    let v_ba = ColBatch::new(
        Schema::new(vec![Field {
            name: "v".into(),
            ch_type: ChType::Variant(vec![ChType::String, ChType::UInt64]),
        }]),
        vec![Column::Variant(
            VariantColumn::try_new(
                &[0, 1, 255],
                vec![
                    Column::Utf8(utf8_column(&[b"user_2"])),
                    Column::UInt64(PrimitiveColumn::new(vec![13])),
                ],
            )
            .unwrap(),
        )],
        3,
    );

    for binary_types in [false, true] {
        let mut wire = Vec::new();
        for b in [&v_ab, &v_ba] {
            let chunk = if binary_types {
                encode_block_binary_types(b, &EncodeOptions::default()).unwrap()
            } else {
                encode_block(b, &EncodeOptions::default()).unwrap()
            };
            wire.extend(chunk);
        }

        let mut r = ByteReader::new(&wire);
        let mut v_batch = ColBatch::default();
        for expected in [&v_ab, &v_ba] {
            let got = if binary_types {
                decode_next_block_binary_types_into(&mut r, &opts, &mut v_batch).unwrap()
            } else {
                decode_next_block_into(&mut r, &opts, &mut v_batch).unwrap()
            };
            assert!(got);
            assert_eq!(&v_batch, expected);
        }
    }
}

#[test]
fn binary_types_into_multi_block_reuse_and_parity() {
    let schema = Schema::new(vec![
        Field {
            name: "id".into(),
            ch_type: ChType::Int64,
        },
        Field {
            name: "dyn".into(),
            ch_type: ChType::Dynamic { max_types: 16 },
        },
        Field {
            name: "q".into(),
            ch_type: ChType::QBit {
                element_type: QBitElementType::Float32,
                dimension: 4,
            },
        },
    ]);

    let make = |rows: usize| -> ColBatch {
        let dyn_col = if rows == 0 {
            DynamicColumn::try_new(&[], Vec::new()).unwrap()
        } else {
            DynamicColumn::try_new(
                &(0..rows)
                    .map(|r| if r % 2 == 0 { 0 } else { u32::MAX })
                    .collect::<Vec<_>>(),
                vec![DynamicChild::Typed {
                    ch_type: ChType::String,
                    values: Column::Utf8(utf8_column(
                        &(0..rows.div_ceil(2))
                            .map(|_| b"user_1".as_slice())
                            .collect::<Vec<_>>(),
                    )),
                }],
            )
            .unwrap()
        };
        let qbit_vals = Column::Float32(PrimitiveColumn::new(
            (0..rows * 4).map(|i| (i as f32) * 0.5).collect(),
        ));
        ColBatch::new(
            schema.clone(),
            vec![
                Column::Int64(PrimitiveColumn::new(
                    (0..rows).map(|r| 13 + r as i64).collect(),
                )),
                Column::Dynamic(dyn_col),
                Column::QBit(QBitColumn::new(qbit_vals, 4)),
            ],
            rows,
        )
    };

    let enc_opts = EncodeOptions {
        protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
        ..EncodeOptions::default()
    };
    let dec_opts = DecodeOptions {
        protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
        ..DecodeOptions::default()
    };

    let mut wire = Vec::new();
    for rows in [16usize, 0, 7] {
        wire.extend(encode_block_binary_types(&make(rows), &enc_opts).unwrap());
    }

    let mut reader = ByteReader::new(&wire);
    let mut ref_reader = ByteReader::new(&wire);
    let mut batch = ColBatch::default();

    assert!(decode_next_block_binary_types_into(&mut reader, &dec_opts, &mut batch).unwrap());
    assert_eq!(
        batch,
        decode_next_block_binary_types(&mut ref_reader, &dec_opts)
            .unwrap()
            .unwrap()
    );
    let id_ptr = match batch.column(0) {
        Column::Int64(c) => c.values.as_ptr(),
        _ => panic!("expected Int64"),
    };

    assert!(decode_next_block_binary_types_into(&mut reader, &dec_opts, &mut batch).unwrap());
    assert_eq!(
        batch,
        decode_next_block_binary_types(&mut ref_reader, &dec_opts)
            .unwrap()
            .unwrap()
    );

    assert!(decode_next_block_binary_types_into(&mut reader, &dec_opts, &mut batch).unwrap());
    assert_eq!(
        batch,
        decode_next_block_binary_types(&mut ref_reader, &dec_opts)
            .unwrap()
            .unwrap()
    );
    match batch.column(0) {
        Column::Int64(c) => assert_eq!(c.values.as_ptr(), id_ptr),
        _ => panic!("expected Int64"),
    }
    assert!(!decode_next_block_binary_types_into(&mut reader, &dec_opts, &mut batch).unwrap());
}

#[test]
fn untrusted_old_batch_still_enforces_serialization_marker_and_budget() {
    // 1. A matching leaf header in `batch` must NOT bypass the custom
    // serialization marker check at revision >= 54454, even at 0 rows!
    for num_rows in [0usize, 2] {
        let mut batch = ColBatch::new(
            Schema::new(vec![Field {
                name: "x".into(),
                ch_type: ChType::Int64,
            }]),
            vec![Column::Int64(PrimitiveColumn::new(vec![13, 79]))],
            2,
        );
        let mut builder = BlockBuilder::new()
            .revision(DBMS_MIN_REVISION_WITH_CUSTOM_SERIALIZATION)
            .header(1, num_rows)
            .column_header_with_custom("x", "Int64", 0x01, &[]);
        if num_rows > 0 {
            builder = builder.int64_data(&[13, 79]);
        }
        let wire = builder.build();
        let opts = DecodeOptions {
            protocol_revision: DBMS_MIN_REVISION_WITH_CUSTOM_SERIALIZATION,
            ..DecodeOptions::default()
        };
        let err =
            decode_next_block_into(&mut ByteReader::new(&wire), &opts, &mut batch).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::UnsupportedSerialization {
                serialization_byte: 0x01,
                ..
            }
        ));
        assert_empty_default_and_ffi_encode_safe(&batch);
    }

    // 2. A caller-mutated `ColBatch` with mismatched `schema.fields` and
    // `columns` lengths still decodes cleanly into a consistent batch.
    let mut ragged_old = ColBatch {
        schema: Schema::new(vec![
            Field {
                name: "x".into(),
                ch_type: ChType::Int64,
            },
            Field {
                name: "extra".into(),
                ch_type: ChType::String,
            },
        ]),
        columns: Vec::new(),
        num_rows: 99,
    };
    let valid_block = BlockBuilder::new()
        .header(1, 2)
        .column_header("x", "Int64")
        .int64_data(&[13, 79])
        .build();
    assert!(decode_next_block_into(
        &mut ByteReader::new(&valid_block),
        &DecodeOptions::default(),
        &mut ragged_old,
    )
    .unwrap());
    assert_eq!(ragged_old.num_columns(), 1);
    assert_eq!(ragged_old.schema.num_fields(), 1);
    assert_eq!(ragged_old.num_rows, 2);

    // 3. `AllocationBudget` is still charged even when `batch` already holds
    // a JSON column from a prior block!
    let json_batch = ColBatch::new(
        Schema::new(vec![Field {
            name: "doc".into(),
            ch_type: parse_ch_type("JSON").unwrap(),
        }]),
        vec![Column::Json(JsonColumn::structured(
            StructuredJson::from_parts(
                Vec::new(),
                Vec::new(),
                vec![0; 17],
                Utf8Column::new(vec![0], Vec::new()),
                Utf8Column::new(vec![0], Vec::new()),
                16,
            ),
        ))],
        16,
    );
    let enc_opts = EncodeOptions {
        flattened_dynamic: true,
        ..EncodeOptions::default()
    };
    let flattened_wire = encode_block(&json_batch, &enc_opts).unwrap();

    let mut reused = json_batch;
    let tight_opts = DecodeOptions {
        max_synthetic_allocation_bytes: 64, // 17 * 8 = 136 > 64
        ..DecodeOptions::default()
    };
    let err = decode_next_block_into(
        &mut ByteReader::new(&flattened_wire),
        &tight_opts,
        &mut reused,
    )
    .unwrap_err();
    assert!(matches!(err, DecodeError::ResourceLimit { .. }));
    assert_empty_default_and_ffi_encode_safe(&reused);
}

#[test]
fn eof_and_error_safety_contract_for_ffi_and_encode() {
    let seed_batch = || -> ColBatch {
        let block = BlockBuilder::new()
            .header(2, 64)
            .column_header("id", "Int64")
            .int64_data(&(0..64).map(|i| 13 + i).collect::<Vec<_>>())
            .column_header("name", "String")
            .string_data(&vec!["user_1"; 64])
            .build();
        let mut b = ColBatch::default();
        assert!(decode_next_block_into(
            &mut ByteReader::new(&block),
            &DecodeOptions::default(),
            &mut b
        )
        .unwrap());
        b
    };

    let recovery_block = BlockBuilder::new()
        .header(2, 2)
        .column_header("id", "Int64")
        .int64_data(&[13, 79])
        .column_header("name", "String")
        .string_data(&["user_1", "user_2"])
        .build();
    let expected_recovery = decode_next_block(
        &mut ByteReader::new(&recovery_block),
        &DecodeOptions::default(),
    )
    .unwrap()
    .unwrap();

    // Case 1: Clean boundary EOF at rev 0 and rev 54485 preserves data AND
    // buffer capacities/pointers untouched.
    for rev in [0u64, DBMS_TCP_PROTOCOL_VERSION] {
        let mut batch = seed_batch();
        let snapshot = batch.clone();
        let (id_ptr, id_cap, str_ptr, str_cap) = match (batch.column(0), batch.column(1)) {
            (Column::Int64(i), Column::Utf8(s)) => (
                i.values.as_ptr(),
                i.values.capacity(),
                s.data.as_ptr(),
                s.data.capacity(),
            ),
            _ => panic!("expected seeded columns"),
        };
        let opts = DecodeOptions {
            protocol_revision: rev,
            ..DecodeOptions::default()
        };
        assert!(!decode_next_block_into(&mut ByteReader::new(&[]), &opts, &mut batch).unwrap());
        assert_eq!(batch, snapshot);
        match (batch.column(0), batch.column(1)) {
            (Column::Int64(i), Column::Utf8(s)) => {
                assert_eq!(i.values.as_ptr(), id_ptr);
                assert_eq!(i.values.capacity(), id_cap);
                assert_eq!(s.data.as_ptr(), str_ptr);
                assert_eq!(s.data.capacity(), str_cap);
            }
            _ => panic!("expected seeded columns"),
        }
    }

    // Case 2: Late truncation after column 0 shrank from 64 rows to 5 rows and
    // column 1 truncated mid-string!
    {
        let mut batch = seed_batch();
        let full_second = BlockBuilder::new()
            .header(2, 5)
            .column_header("id", "Int64")
            .int64_data(&[1, 2, 3, 4, 5])
            .column_header("name", "String")
            .string_data(&["user_1", "user_2", "user_3", "user_4", "user_5"])
            .build();
        let truncated_second = &full_second[..full_second.len() - 4];
        let err = decode_next_block_into(
            &mut ByteReader::new(truncated_second),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap_err();
        assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));
        assert_empty_default_and_ffi_encode_safe(&batch);

        // Retry with a valid block cleanly succeeds.
        assert!(decode_next_block_into(
            &mut ByteReader::new(&recovery_block),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap());
        assert_eq!(batch, expected_recovery);
    }

    // Case 3: Nested column error inside Array(LowCardinality(String)) after
    // outer offsets were already written into the reused ArrayColumn.
    {
        let mut batch = ColBatch::default();
        let valid_nested = BlockBuilder::new()
            .header(1, 2)
            .column_header("arr", "Array(LowCardinality(String))")
            .raw_bytes(&1u64.to_le_bytes()) // hoisted LC key version
            .array_offsets(&[1, 2])
            .raw_bytes(&LC_HAS_ADDITIONAL_KEYS_BIT.to_le_bytes())
            .raw_bytes(&2u64.to_le_bytes())
            .string_data(&["", "user_1"])
            .raw_bytes(&2u64.to_le_bytes())
            .raw_bytes(&[1, 1])
            .build();
        assert!(decode_next_block_into(
            &mut ByteReader::new(&valid_nested),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap());

        let corrupt_nested = BlockBuilder::new()
            .header(1, 2)
            .column_header("arr", "Array(LowCardinality(String))")
            .raw_bytes(&1u64.to_le_bytes())
            .array_offsets(&[1, 2])
            .raw_bytes(&LC_HAS_ADDITIONAL_KEYS_BIT.to_le_bytes())
            .raw_bytes(&2u64.to_le_bytes())
            .string_data(&["", "user_1"])
            .raw_bytes(&2u64.to_le_bytes())
            .raw_bytes(&[1, 99]) // out-of-range dictionary index
            .build();
        let err = decode_next_block_into(
            &mut ByteReader::new(&corrupt_nested),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap_err();
        assert!(matches!(err, DecodeError::InvalidLowCardinality { .. }));
        assert_empty_default_and_ffi_encode_safe(&batch);

        assert!(decode_next_block_into(
            &mut ByteReader::new(&recovery_block),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap());
        assert_eq!(batch, expected_recovery);
    }

    // Case 4: Unsupported protocol revision resets `batch` even when input is empty!
    {
        let mut batch = seed_batch();
        let bad_opts = DecodeOptions {
            protocol_revision: DBMS_TCP_PROTOCOL_VERSION + 1,
            ..DecodeOptions::default()
        };
        let err =
            decode_next_block_into(&mut ByteReader::new(&[]), &bad_opts, &mut batch).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::UnsupportedProtocolRevision { .. }
        ));
        assert_empty_default_and_ffi_encode_safe(&batch);

        assert!(decode_next_block_into(
            &mut ByteReader::new(&recovery_block),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap());
        assert_eq!(batch, expected_recovery);
    }

    // Case 5: Partial BlockInfo preamble and partial header counts both reset
    // `batch` to `ColBatch::default()`.
    {
        let mut batch = seed_batch();
        let framed_opts = DecodeOptions {
            protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
            ..DecodeOptions::default()
        };
        let err = decode_next_block_into(&mut ByteReader::new(&[0x01]), &framed_opts, &mut batch)
            .unwrap_err();
        assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));
        assert_empty_default_and_ffi_encode_safe(&batch);

        let mut batch = seed_batch();
        // num_cols = 2, missing num_rows varint.
        let err = decode_next_block_into(
            &mut ByteReader::new(&[0x02]),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap_err();
        assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));
        assert_empty_default_and_ffi_encode_safe(&batch);

        assert!(decode_next_block_into(
            &mut ByteReader::new(&recovery_block),
            &DecodeOptions::default(),
            &mut batch,
        )
        .unwrap());
        assert_eq!(batch, expected_recovery);
    }
}

#[test]
fn ffi_export_zero_row_reused_batch_and_arc_get_mut_lifecycle() {
    let populated_wire = BlockBuilder::new()
        .header(4, 3)
        .column_header("id", "Int64")
        .int64_data(&[13, 79, 101])
        .column_header("tag", "Nullable(String)")
        .null_map(&[false, true, false])
        .string_data(&["user_1", "", "user_2"])
        .column_header("nums", "Array(Int32)")
        .array_offsets(&[2, 2, 3])
        .int32_data(&[13, 79, 105])
        .column_header("flag", "Bool")
        .raw_bytes(&[1, 0, 1])
        .build();

    let zero_row_wire = BlockBuilder::new()
        .header(4, 0)
        .column_header("id", "Int64")
        .column_header("tag", "Nullable(String)")
        .column_header("nums", "Array(Int32)")
        .column_header("flag", "Bool")
        .build();

    let next_populated_wire = BlockBuilder::new()
        .header(4, 2)
        .column_header("id", "Int64")
        .int64_data(&[17, 23])
        .column_header("tag", "Nullable(String)")
        .null_map(&[false, false])
        .string_data(&["user_1", "user_2"])
        .column_header("nums", "Array(Int32)")
        .array_offsets(&[1, 3])
        .int32_data(&[13, 79, 101])
        .column_header("flag", "Bool")
        .raw_bytes(&[0, 1])
        .build();

    let opts = DecodeOptions::default();
    let mut arc_batch = Arc::new(ColBatch::default());

    // Decode a populated 3-row block, then reuse into a 0-row block so column
    // buffers have `len == 0` and `capacity > 0`.
    assert!(decode_next_block_into(
        &mut ByteReader::new(&populated_wire),
        &opts,
        Arc::get_mut(&mut arc_batch).expect("unique Arc before export"),
    )
    .unwrap());
    assert!(decode_next_block_into(
        &mut ByteReader::new(&zero_row_wire),
        &opts,
        Arc::get_mut(&mut arc_batch).expect("unique Arc before export"),
    )
    .unwrap());
    assert_eq!(arc_batch.num_rows, 0);
    let id_ptr = match arc_batch.column(0) {
        Column::Int64(c) => {
            assert_eq!(c.values.len(), 0);
            assert!(c.values.capacity() >= 3);
            c.values.as_ptr()
        }
        _ => panic!("expected Int64"),
    };
    match arc_batch.column(1) {
        Column::Utf8(c) => {
            assert_eq!(c.len(), 0);
            assert!(c.data.capacity() >= 12);
        }
        _ => panic!("expected Utf8"),
    }

    // 1. Export the 0-row reused batch via `export_batch` and verify the
    // `Arc::get_mut` ownership lifecycle across live export and release.
    // Safety: `schema` and `array` are distinct zero-initialized Arrow C Data
    // structs, `arc_batch` has one physical column per schema field, and both
    // release callbacks are invoked before `schema` and `array` go out of scope.
    unsafe {
        let mut schema = std::mem::zeroed::<ArrowSchema>();
        let mut array = std::mem::zeroed::<ArrowArray>();
        export_batch(&arc_batch, &mut schema, &mut array).expect("0-row reused batch FFI export");
        assert_eq!(schema.n_children(), 4);
        assert_eq!(array.length(), 0);
        assert_eq!(array.n_children(), 4);

        // While `array` is live, its private data retains a strong reference to
        // `arc_batch`, preventing in-place mutation.
        assert!(Arc::get_mut(&mut arc_batch).is_none());

        schema.release_if_set();
        // `schema` does not own `Arc<ColBatch>`; `array` still holds its clone.
        assert!(Arc::get_mut(&mut arc_batch).is_none());

        array.release_if_set();
    }

    // Once `array` is released, `arc_batch` is unique again and reuses its
    // backing buffers on the next `decode_next_block_into` call.
    let batch_mut = Arc::get_mut(&mut arc_batch).expect("unique Arc after ArrowArray release");
    assert!(
        decode_next_block_into(&mut ByteReader::new(&next_populated_wire), &opts, batch_mut)
            .unwrap()
    );
    match arc_batch.column(0) {
        Column::Int64(c) => {
            assert_eq!(c.values, vec![17, 23]);
            assert_eq!(c.values.as_ptr(), id_ptr);
        }
        _ => panic!("expected Int64"),
    }

    // Decode back to 0 rows (keeping capacity > 0) and export via
    // `export_chunks_to_stream` as well.
    assert!(decode_next_block_into(
        &mut ByteReader::new(&zero_row_wire),
        &opts,
        Arc::get_mut(&mut arc_batch).expect("unique Arc before stream export"),
    )
    .unwrap());
    let stream_schema = arc_batch.schema.clone();
    // Safety: `stream`, `out_schema`, `out_batch`, and `end_batch` are distinct
    // zero-initialized Arrow C Data structs, `arc_batch` matches `stream_schema`
    // (`arc_batch.columns.len() == stream_schema.num_fields()`), and every
    // exported handle is released before leaving scope.
    unsafe {
        let mut stream = std::mem::zeroed::<ArrowArrayStream>();
        export_chunks_to_stream(stream_schema, vec![Arc::clone(&arc_batch)], &mut stream);
        assert!(Arc::get_mut(&mut arc_batch).is_none());

        let mut out_schema = std::mem::zeroed::<ArrowSchema>();
        assert_eq!(stream.read_schema(&mut out_schema), 0);
        assert_eq!(out_schema.n_children(), 4);
        out_schema.release_if_set();

        let mut out_batch = std::mem::zeroed::<ArrowArray>();
        assert_eq!(stream.read_next(&mut out_batch), 0);
        assert!(!out_batch.is_released());
        assert_eq!(out_batch.length(), 0);
        assert_eq!(out_batch.n_children(), 4);
        assert!(Arc::get_mut(&mut arc_batch).is_none());
        out_batch.release_if_set();

        let mut end_batch = std::mem::zeroed::<ArrowArray>();
        assert_eq!(stream.read_next(&mut end_batch), 0);
        assert!(end_batch.is_released());

        stream.release_if_set();
    }

    // After both the yielded batch and the stream are released, `arc_batch` is
    // once again uniquely owned and reusable without reallocation.
    let batch_mut = Arc::get_mut(&mut arc_batch).expect("unique Arc after stream release");
    assert!(
        decode_next_block_into(&mut ByteReader::new(&next_populated_wire), &opts, batch_mut)
            .unwrap()
    );
    match arc_batch.column(0) {
        Column::Int64(c) => assert_eq!(c.values.as_ptr(), id_ptr),
        _ => panic!("expected Int64"),
    }
}
