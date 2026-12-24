use std::sync::Arc;

use super::*;
use crate::column::{
    ArrayColumn, BoolColumn, DynamicColumn, JsonColumn, NothingColumn, StructuredJson, TupleColumn,
    VariantColumn,
};
use crate::native::decode::{
    decode_all_bytes_binary_types, DBMS_MIN_REVISION_WITH_CUSTOM_SERIALIZATION,
};

/// Assert that `encoded_block_len*` matches `encode_block*` byte-for-byte in
/// both text and binary-type modes, and that pre-reserving `try_reserve_exact`
/// writes into `out` with zero reallocations!
fn assert_exact_len_and_no_realloc(batch: &ColBatch, options: &EncodeOptions) {
    let exact_text = encoded_block_len(batch, options).unwrap();
    let owned_text = encode_block(batch, options).unwrap();
    assert_eq!(exact_text, owned_text.len());
    assert_eq!(owned_text.capacity(), exact_text);

    let mut out_text = Vec::new();
    let prepared_text = prepare_encode_block(batch, options).unwrap();
    assert_eq!(prepared_text.encoded_len(), exact_text);
    out_text.try_reserve_exact(exact_text).unwrap();
    let text_ptr = out_text.as_ptr();
    let text_cap = out_text.capacity();
    prepared_text.encode_into(&mut out_text).unwrap();
    assert_eq!(out_text, owned_text);
    assert_eq!(out_text.capacity(), text_cap);
    if exact_text > 0 {
        assert_eq!(out_text.as_ptr(), text_ptr);
    }

    let mut out_text_direct = Vec::new();
    encode_block_into(batch, options, &mut out_text_direct).unwrap();
    assert_eq!(out_text_direct, owned_text);

    let exact_bin = encoded_block_len_binary_types(batch, options).unwrap();
    let owned_bin = encode_block_binary_types(batch, options).unwrap();
    assert_eq!(exact_bin, owned_bin.len());
    assert_eq!(owned_bin.capacity(), exact_bin);

    let mut out_bin = Vec::new();
    let prepared_bin = prepare_encode_block_binary_types(batch, options).unwrap();
    assert_eq!(prepared_bin.encoded_len(), exact_bin);
    out_bin.try_reserve_exact(exact_bin).unwrap();
    let bin_ptr = out_bin.as_ptr();
    let bin_cap = out_bin.capacity();
    prepared_bin.encode_into(&mut out_bin).unwrap();
    assert_eq!(out_bin, owned_bin);
    assert_eq!(out_bin.capacity(), bin_cap);
    if exact_bin > 0 {
        assert_eq!(out_bin.as_ptr(), bin_ptr);
    }

    let mut out_bin_direct = Vec::new();
    encode_block_binary_types_into(batch, options, &mut out_bin_direct).unwrap();
    assert_eq!(out_bin_direct, owned_bin);
}

#[test]
fn exact_len_matches_across_all_types_and_revisions() {
    let medium_str = vec![b'p'; 200]; // 2-byte varint length prefix (>= 128)
    let large_str = vec![b'q'; 17_000]; // 3-byte varint length prefix (>= 16384)

    // Wide u16-indexed LowCardinality dictionary (260 keys -> 2-byte indexes).
    let mut wide_dict_vals: Vec<Vec<u8>> =
        (0..260).map(|i| format!("k_{i}").into_bytes()).collect();
    wide_dict_vals[0].clear();
    let wide_dict_slices: Vec<&[u8]> = wide_dict_vals.iter().map(Vec::as_slice).collect();
    let wide_lc = DictionaryColumn::new_nullable(
        vec![1, 0, 259],
        Column::Utf8(utf8_column(&wide_dict_slices)),
        Bitmap::from_ch_null_map(&[0, 1, 0]),
    );

    // Dynamic with SharedVariant (forces V1/V2) and Dynamic without SharedVariant
    // (switches between V1/V2 and Flattened with `options.flattened_dynamic`).
    let dyn_with_shared = DynamicColumn::try_new(
        &[0, 1, u32::MAX],
        vec![
            DynamicChild::Typed {
                ch_type: ChType::Int64,
                values: Column::Int64(PrimitiveColumn::new(vec![13])),
            },
            DynamicChild::Shared(utf8_column(&[b"\x15\x06user_1"])),
        ],
    )
    .unwrap();
    let dyn_sharedless = DynamicColumn::try_new(
        &[0, 1, u32::MAX],
        vec![
            DynamicChild::Typed {
                ch_type: ChType::UInt32,
                values: Column::UInt32(PrimitiveColumn::new(vec![79])),
            },
            DynamicChild::Typed {
                ch_type: ChType::String,
                values: Column::Utf8(utf8_column(&[b"user_2"])),
            },
        ],
    )
    .unwrap();

    // JSON in Text mode, Structured mode with shared data, and Structured mode
    // with empty shared data (Flattened when `flattened_dynamic` is true).
    let json_text = JsonColumn::text(utf8_column(&[
        b"{\"n\":13}",
        b"{\"n\":79}",
        b"{\"u\":\"user_1\"}",
    ]));
    let json_with_shared = JsonColumn::structured(
        StructuredJson::try_new(
            vec![(
                "a".into(),
                Column::Int64(PrimitiveColumn::new(vec![13, 79, 101])),
            )],
            vec![("d".into(), dyn_sharedless.clone())],
            vec![0, 1, 1, 2],
            utf8_column(&[b"extra_1", b"extra_2"]),
            utf8_column(&[b"\x0a\x0d\0\0\0\0\0\0\0", b"\x0a\x4f\0\0\0\0\0\0\0"]),
            3,
        )
        .unwrap(),
    )
    .with_validity(Some(Bitmap::from_ch_null_map(&[0, 1, 0])));

    let json_flattenable = JsonColumn::structured(
        StructuredJson::try_new(
            vec![(
                "a".into(),
                Column::Int64(PrimitiveColumn::new(vec![13, 79, 101])),
            )],
            vec![("d".into(), dyn_sharedless.clone())],
            vec![0, 0, 0, 0],
            Utf8Column::new(vec![0], Vec::new()),
            Utf8Column::new(vec![0], Vec::new()),
            3,
        )
        .unwrap(),
    );

    let batch = ColBatch::new(
        Schema::new(vec![
            Field {
                name: "nothing".into(),
                ch_type: ChType::Nothing,
            },
            Field {
                name: "bools".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Bool)),
            },
            Field {
                name: "all_valid_i32".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Int32)),
            },
            Field {
                name: "bf16".into(),
                ch_type: ChType::BFloat16,
            },
            Field {
                name: "qbit".into(),
                ch_type: ChType::QBit {
                    element_type: QBitElementType::Float32,
                    dimension: 13,
                },
            },
            Field {
                name: "lc_wide".into(),
                ch_type: ChType::LowCardinality(Box::new(ChType::Nullable(Box::new(
                    ChType::String,
                )))),
            },
            Field {
                name: "arr_empty_lc".into(),
                ch_type: ChType::Array(Box::new(ChType::LowCardinality(Box::new(ChType::String)))),
            },
            Field {
                name: "unit_tup".into(),
                ch_type: ChType::Tuple(Vec::new()),
            },
            Field {
                name: "kv".into(),
                ch_type: ChType::Map(Box::new(ChType::String), Box::new(ChType::Int64)),
            },
            Field {
                name: "var".into(),
                ch_type: ChType::Variant(vec![ChType::Int64, ChType::String]),
            },
            Field {
                name: "dyn_shared".into(),
                ch_type: ChType::Dynamic { max_types: 16 },
            },
            Field {
                name: "dyn_flat".into(),
                ch_type: ChType::Dynamic { max_types: 16 },
            },
            Field {
                name: "json_text".into(),
                ch_type: parse_ch_type("JSON").unwrap(),
            },
            Field {
                name: "json_shared".into(),
                ch_type: ChType::Nullable(Box::new(parse_ch_type("JSON(a Int64)").unwrap())),
            },
            Field {
                name: "json_flat".into(),
                ch_type: parse_ch_type("JSON(a Int64)").unwrap(),
            },
            Field {
                name: "agg".into(),
                ch_type: parse_ch_type("AggregateFunction(count)").unwrap(),
            },
            Field {
                name: "short_str".into(),
                ch_type: ChType::String,
            },
            // Final column is a wide String column (>=128 B and >=16384 B varint
            // prefixes) to verify exact reservation on the last column!
            Field {
                name: "wide_str_tail".into(),
                ch_type: ChType::String,
            },
        ]),
        vec![
            Column::Nothing(NothingColumn::new(3)),
            Column::Bool(BoolColumn::from_wire_bytes_nullable(
                &[1, 0, 1],
                Bitmap::from_ch_null_map(&[0, 1, 0]),
            )),
            // Nullable column with `validity: None` (all-valid fast path).
            Column::Int32(PrimitiveColumn::new(vec![13, 79, 105])),
            Column::BFloat16(PrimitiveColumn::new(vec![
                [0x00, 0x3f],
                [0x80, 0x3f],
                [0x00, 0x40],
            ])),
            Column::QBit(QBitColumn::new(
                Column::Float32(PrimitiveColumn::new(
                    (0..39).map(|i| i as f32 * 0.25).collect(),
                )),
                13,
            )),
            Column::Dictionary(wide_lc),
            Column::Array(ArrayColumn::new(
                vec![0, 0, 0, 0],
                Column::Dictionary(DictionaryColumn::new(
                    Vec::new(),
                    Column::Utf8(Utf8Column::new(vec![0], Vec::new())),
                )),
            )),
            Column::Tuple(TupleColumn::new(Vec::new(), 3)),
            Column::Map(map_column(
                vec![0, 1, 1, 2],
                Column::Utf8(utf8_column(&[b"k1", b"k2"])),
                Column::Int64(PrimitiveColumn::new(vec![13, 79])),
            )),
            Column::Variant(
                VariantColumn::try_new(
                    &[0, 1, 255],
                    vec![
                        Column::Int64(PrimitiveColumn::new(vec![13])),
                        Column::Utf8(utf8_column(&[b"user_1"])),
                    ],
                )
                .unwrap(),
            ),
            Column::Dynamic(dyn_with_shared),
            Column::Dynamic(dyn_sharedless),
            Column::Json(json_text),
            Column::Json(json_with_shared),
            Column::Json(json_flattenable),
            Column::AggregateState(AggregateStateColumn::new(
                vec![0, 1, 2, 4],
                vec![13, 79, 0x80, 0x02],
            )),
            Column::Utf8(utf8_column(&[b"user_1", b"", b"user_2"])),
            Column::Utf8(utf8_column(&[b"short", &medium_str, &large_str])),
        ],
        3,
    );

    for revision in [
        0u64,
        DBMS_MIN_REVISION_WITH_CUSTOM_SERIALIZATION,
        54460,
        DBMS_TCP_PROTOCOL_VERSION,
    ] {
        for flattened in [false, true] {
            let opts = EncodeOptions {
                protocol_revision: revision,
                flattened_dynamic: flattened,
            };
            assert_exact_len_and_no_realloc(&batch, &opts);
        }
    }
}

#[test]
fn exact_len_zero_rows_and_short_string_final_column_no_realloc() {
    // Regression guard for the old `col.data.len() + col.offsets.len()` off-by-one
    // reservation in `encode_string_data`: when the final column is a short
    // String column (`data.len() < 128`), exact pre-reservation must NEVER
    // reallocate!
    for row_count in [0usize, 1, 7, 8, 9] {
        let bool_wire: Vec<u8> = (0..row_count).map(|r| (r % 2) as u8).collect();
        let null_wire: Vec<u8> = (0..row_count).map(|r| u8::from(r % 3 == 1)).collect();
        let strs: Vec<&[u8]> = (0..row_count).map(|_| b"user_1".as_slice()).collect();

        let batch = ColBatch::new(
            Schema::new(vec![
                Field {
                    name: "b".into(),
                    ch_type: ChType::Nullable(Box::new(ChType::Bool)),
                },
                Field {
                    name: "s".into(),
                    ch_type: ChType::String,
                },
            ]),
            vec![
                Column::Bool(BoolColumn::from_wire_bytes_nullable(
                    &bool_wire,
                    Bitmap::from_ch_null_map(&null_wire),
                )),
                Column::Utf8(if row_count == 0 {
                    Utf8Column::new(vec![0], Vec::new())
                } else {
                    utf8_column(&strs)
                }),
            ],
            row_count,
        );

        for revision in [
            0u64,
            DBMS_MIN_REVISION_WITH_CUSTOM_SERIALIZATION,
            54460,
            DBMS_TCP_PROTOCOL_VERSION,
        ] {
            let opts = EncodeOptions {
                protocol_revision: revision,
                ..EncodeOptions::default()
            };
            assert_exact_len_and_no_realloc(&batch, &opts);
        }
    }

    assert_exact_len_and_no_realloc(&ColBatch::default(), &EncodeOptions::default());
}

#[test]
fn encode_chunked_presizes_exact_total_and_encode_into_preserves_prefix() {
    let schema = Schema::new(vec![
        Field {
            name: "id".into(),
            ch_type: ChType::Int64,
        },
        Field {
            name: "tag".into(),
            ch_type: ChType::DateTime {
                timezone: Some("UTC".into()),
            },
        },
        Field {
            name: "name".into(),
            ch_type: ChType::String,
        },
    ]);

    let c1 = Arc::new(ColBatch::new(
        schema.clone(),
        vec![
            Column::Int64(PrimitiveColumn::new(vec![13, 79])),
            Column::DateTime(PrimitiveColumn::new(vec![1_700_000_013, 1_700_000_079])),
            Column::Utf8(utf8_column(&[b"user_1", b"user_2"])),
        ],
        2,
    ));
    let c2 = Arc::new(ColBatch::new(
        schema.clone(),
        vec![
            Column::Int64(PrimitiveColumn::new(vec![105])),
            Column::DateTime(PrimitiveColumn::new(vec![1_700_000_105])),
            Column::Utf8(utf8_column(&[&vec![b'z'; 300]])),
        ],
        1,
    ));
    let chunked = ChunkedBatch {
        schema: schema.clone(),
        chunks: vec![Arc::clone(&c1), Arc::clone(&c2)],
    };

    let opts = EncodeOptions {
        protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
        ..EncodeOptions::default()
    };
    let dec_opts = DecodeOptions {
        protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
        ..DecodeOptions::default()
    };

    let text_stream = encode_chunked(&chunked, &opts).unwrap();
    let expected_text_len =
        encoded_block_len(&c1, &opts).unwrap() + encoded_block_len(&c2, &opts).unwrap();
    assert_eq!(text_stream.len(), expected_text_len);
    assert_eq!(text_stream.capacity(), expected_text_len);
    assert_eq!(decode_all_bytes(&text_stream, &dec_opts).unwrap(), chunked);

    let bin_stream = encode_chunked_binary_types(&chunked, &opts).unwrap();
    let expected_bin_len = encoded_block_len_binary_types(&c1, &opts).unwrap()
        + encoded_block_len_binary_types(&c2, &opts).unwrap();
    assert_eq!(bin_stream.len(), expected_bin_len);
    assert_eq!(bin_stream.capacity(), expected_bin_len);
    assert_eq!(
        decode_all_bytes_binary_types(&bin_stream, &dec_opts).unwrap(),
        chunked
    );

    // Appending to a non-empty `out` preserves prefix bytes on both `Ok` and `Err`.
    let prefix = b"packet-header:";
    let mut out = prefix.to_vec();
    encode_block_into(&c1, &opts, &mut out).unwrap();
    encode_block_into(&c2, &opts, &mut out).unwrap();
    assert_eq!(&out[..prefix.len()], prefix);
    assert_eq!(&out[prefix.len()..], text_stream.as_slice());

    let snapshot = out.clone();
    // Invalid batch (mismatched row count) fails validation and leaves `out` untouched.
    let bad_batch = ColBatch {
        schema,
        columns: c1.columns.clone(),
        num_rows: 99,
    };
    assert!(matches!(
        encode_block_into(&bad_batch, &opts, &mut out),
        Err(EncodeError::InconsistentBatch { .. })
    ));
    assert_eq!(out, snapshot);

    assert!(matches!(
        encode_block_binary_types_into(&bad_batch, &opts, &mut out),
        Err(EncodeError::InconsistentBatch { .. })
    ));
    assert_eq!(out, snapshot);

    // Unsupported protocol revision also leaves `out` untouched.
    let bad_opts = EncodeOptions {
        protocol_revision: DBMS_TCP_PROTOCOL_VERSION + 1,
        ..EncodeOptions::default()
    };
    assert!(matches!(
        encode_block_into(&c1, &bad_opts, &mut out),
        Err(EncodeError::UnsupportedProtocolRevision { .. })
    ));
    assert_eq!(out, snapshot);
}

#[test]
fn prepare_encode_block_skips_header_vec_for_canonical_leaves_and_backfills_mixed() {
    let opts = EncodeOptions::default();

    // 1. All-leaf schema: `rendered_headers` stays empty (`capacity == 0`).
    let leaf_batch = ColBatch::new(
        Schema::new(vec![
            Field {
                name: "id".into(),
                ch_type: ChType::Int64,
            },
            Field {
                name: "user".into(),
                ch_type: ChType::String,
            },
            Field {
                name: "flag".into(),
                ch_type: ChType::Bool,
            },
        ]),
        vec![
            Column::Int64(PrimitiveColumn::new(vec![13, 79])),
            Column::Utf8(utf8_column(&[b"user_1", b"user_2"])),
            Column::Bool(BoolColumn::from_wire_bytes(&[1, 0])),
        ],
        2,
    );
    let prepared_leaf = prepare_encode_block(&leaf_batch, &opts).unwrap();
    assert!(prepared_leaf.rendered_headers.is_empty());
    assert_eq!(prepared_leaf.rendered_headers.capacity(), 0);
    let mut leaf_out = Vec::new();
    prepared_leaf.encode_into(&mut leaf_out).unwrap();
    assert_eq!(leaf_out, encode_block(&leaf_batch, &opts).unwrap());

    // 2. Leaf columns followed by non-leaf columns: `rendered_headers` allocates
    // lazily on the first non-leaf column and backfills earlier leaf columns.
    let mixed_batch = ColBatch::new(
        Schema::new(vec![
            Field {
                name: "id".into(),
                ch_type: ChType::Int64,
            },
            Field {
                name: "user".into(),
                ch_type: ChType::String,
            },
            Field {
                name: "opt_score".into(),
                ch_type: ChType::Nullable(Box::new(ChType::Int32)),
            },
            Field {
                name: "code".into(),
                ch_type: ChType::UInt16,
            },
        ]),
        vec![
            Column::Int64(PrimitiveColumn::new(vec![13, 79])),
            Column::Utf8(utf8_column(&[b"user_1", b"user_2"])),
            Column::Int32(PrimitiveColumn::new_nullable(
                vec![13, 0],
                Bitmap::from_ch_null_map(&[0, 1]),
            )),
            Column::UInt16(PrimitiveColumn::new(vec![13, 79])),
        ],
        2,
    );
    let prepared_mixed = prepare_encode_block(&mixed_batch, &opts).unwrap();
    assert_eq!(prepared_mixed.rendered_headers.len(), 4);
    assert_eq!(prepared_mixed.rendered_headers.capacity(), 4);
    assert_eq!(prepared_mixed.rendered_headers[2], "Nullable(Int32)");
    let mut mixed_out = Vec::new();
    prepared_mixed.encode_into(&mut mixed_out).unwrap();
    assert_eq!(mixed_out, encode_block(&mixed_batch, &opts).unwrap());

    // 3. Binary mode never allocates `rendered_headers`, even on non-leaf types.
    let prepared_bin = prepare_encode_block_binary_types(&mixed_batch, &opts).unwrap();
    assert!(prepared_bin.rendered_headers.is_empty());
    assert_eq!(prepared_bin.rendered_headers.capacity(), 0);
    let mut bin_out = Vec::new();
    prepared_bin.encode_into(&mut bin_out).unwrap();
    assert_eq!(
        bin_out,
        encode_block_binary_types(&mixed_batch, &opts).unwrap()
    );
}

#[test]
fn string_varint_boundaries_and_nested_utf8_exact_len() {
    let b127 = vec![b'a'; 127];
    let b128 = vec![b'b'; 128];
    let b16383 = vec![b'c'; 16_383];
    let b16384 = vec![b'd'; 16_384];
    let b2m_minus_1 = vec![b'e'; (1 << 21) - 1];
    let b2m = vec![b'f'; 1 << 21];

    let mut shared_cell = vec![0x15u8, 0x80, 0x01];
    shared_cell.extend_from_slice(&[b's'; 128]);
    let dyn_long_shared = DynamicColumn::try_new(
        &[0, u32::MAX],
        vec![DynamicChild::Shared(utf8_column(&[&shared_cell]))],
    )
    .unwrap();

    let long_json_doc = format!("{{\"payload\":\"{}\"}}", "x".repeat(200));
    let json_long_text = JsonColumn::text(utf8_column(&[long_json_doc.as_bytes(), b"{}"]));

    let long_shared_path = "p".repeat(140);
    let json_long_shared = JsonColumn::structured(
        StructuredJson::try_new(
            Vec::new(),
            Vec::new(),
            vec![0, 1, 1],
            utf8_column(&[long_shared_path.as_bytes()]),
            utf8_column(&[&shared_cell]),
            2,
        )
        .unwrap(),
    );

    let empty_lc_in_array = ArrayColumn {
        offsets: vec![0, 0, 0],
        values: Box::new(Column::Dictionary(DictionaryColumn::new(
            Vec::new(),
            Column::Utf8(Utf8Column::new(vec![0], Vec::new())),
        ))),
    };

    let batch = ColBatch::new(
        Schema::new(vec![
            Field {
                name: "bounds".into(),
                ch_type: ChType::Array(Box::new(ChType::String)),
            },
            Field {
                name: "dyn_shared".into(),
                ch_type: ChType::Dynamic { max_types: 16 },
            },
            Field {
                name: "json_text".into(),
                ch_type: ChType::Json {
                    max_dynamic_paths: 16,
                    max_dynamic_types: 8,
                    typed_paths: Vec::new(),
                    skip_paths: Vec::new(),
                    skip_regexps: Vec::new(),
                },
            },
            Field {
                name: "json_shared".into(),
                ch_type: ChType::Json {
                    max_dynamic_paths: 16,
                    max_dynamic_types: 8,
                    typed_paths: Vec::new(),
                    skip_paths: Vec::new(),
                    skip_regexps: Vec::new(),
                },
            },
            Field {
                name: "empty_arr_lc".into(),
                ch_type: ChType::Array(Box::new(ChType::LowCardinality(Box::new(ChType::String)))),
            },
        ]),
        vec![
            Column::Array(ArrayColumn {
                offsets: vec![0, 3, 7],
                values: Box::new(Column::Utf8(utf8_column(&[
                    b"",
                    &b127,
                    &b128,
                    &b16383,
                    &b16384,
                    &b2m_minus_1,
                    &b2m,
                ]))),
            }),
            Column::Dynamic(dyn_long_shared),
            Column::Json(json_long_text),
            Column::Json(json_long_shared),
            Column::Array(empty_lc_in_array),
        ],
        2,
    );

    for flattened in [false, true] {
        let opts = EncodeOptions {
            protocol_revision: DBMS_TCP_PROTOCOL_VERSION,
            flattened_dynamic: flattened,
        };
        assert_exact_len_and_no_realloc(&batch, &opts);
    }

    // Malformed offsets on `data.len() >= 128` still reject cleanly.
    let bad_offsets_batch = ColBatch::new(
        Schema::new(vec![Field {
            name: "s".into(),
            ch_type: ChType::String,
        }]),
        vec![Column::Utf8(Utf8Column::new(
            vec![0, 100, 50],
            vec![b'x'; 200],
        ))],
        2,
    );
    assert!(matches!(
        encoded_block_len(&bad_offsets_batch, &EncodeOptions::default()),
        Err(EncodeError::InconsistentBatch { .. })
    ));
}
