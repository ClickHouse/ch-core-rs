use super::*;
use crate::column::{VariantLayout, ARROW_UNION_MAX_CHILDREN};

fn as_variant(column: &Column) -> &crate::column::VariantColumn {
    match column {
        Column::Variant(column) => column,
        other => panic!("expected Variant column, got {other:?}"),
    }
}

#[test]
fn variant_preserves_text_header_order() {
    use crate::native::encode::{encode_block, EncodeOptions};
    use crate::native::stream_decoder::{BlockBoundary, BlockScanner};

    for (name, rendered, first_is_tuple) in [
        (
            "Variant(Tuple(a UInt8), Tuple(values UInt8))",
            "Variant(Tuple(a UInt8), Tuple(`values` UInt8))",
            true,
        ),
        (
            "Variant(Tuple(from UInt8), String)",
            "Variant(Tuple(`from` UInt8), String)",
            true,
        ),
        (
            "Variant(Tuple(`values` UInt8), Tuple(a UInt8))",
            "Variant(Tuple(`values` UInt8), Tuple(a UInt8))",
            true,
        ),
        (
            "Variant(String, Tuple(from UInt8))",
            "Variant(String, Tuple(`from` UInt8))",
            false,
        ),
    ] {
        let mut builder = BlockBuilder::new()
            .header(2, 2)
            .column_header("v", name)
            .raw_bytes(&0u64.to_le_bytes())
            .raw_bytes(&[1, 0]);
        builder = if !first_is_tuple {
            builder.string_data(&["user_1"]).raw_bytes(&[79])
        } else if rendered.ends_with("String)") {
            builder.raw_bytes(&[13]).string_data(&["user_2"])
        } else {
            builder.raw_bytes(&[13, 79])
        };
        let data = builder
            .column_header("id", "UInt8")
            .raw_bytes(&[1, 2])
            .build();
        let options = DecodeOptions::default();
        let decoded = decode_all_bytes(&data, &options).unwrap();
        let mut scanner = BlockScanner::new(options.clone());
        for end in 0..data.len() {
            assert_eq!(scanner.scan(&data[..end]).unwrap(), BlockBoundary::NeedMore);
        }
        assert_eq!(
            scanner.scan(&data).unwrap(),
            BlockBoundary::Complete {
                consumed: data.len(),
                num_columns: 2,
                num_rows: 2,
            }
        );
        assert_eq!(
            native_header_columns(&data, &options).unwrap(),
            [
                ("v".to_owned(), name.to_owned()),
                ("id".to_owned(), "UInt8".to_owned()),
            ]
        );
        let mut batch = decoded.chunks[0].as_ref().clone();
        assert_eq!(decoded.schema.fields[0].ch_type.to_string(), rendered);
        let variant = as_variant(batch.column(0));
        let ChType::Variant(types) = &batch.schema.fields[0].ch_type else {
            panic!("expected Variant type");
        };
        for (row, (child, expected)) in [(1, 79), (0, 13)].into_iter().enumerate() {
            assert_eq!(variant.value_position(row), Some((child, 0)));
            match (&types[child as usize], &variant.variants[child as usize]) {
                (ChType::Tuple(_), Column::Tuple(tuple)) => {
                    let Column::UInt8(values) = &tuple.fields[0] else {
                        panic!("expected UInt8 field");
                    };
                    assert_eq!(values.values, [expected]);
                }
                (ChType::String, Column::Utf8(values)) => {
                    assert_eq!(
                        values.value(0),
                        if row == 0 { b"user_2" } else { b"user_1" }
                    );
                }
                other => panic!("unexpected alternative {other:?}"),
            }
        }
        batch.schema.fields[0].ch_type = parse_wire_type(name).unwrap();
        let bytes = encode_block(&batch, &EncodeOptions::default()).unwrap();
        assert_eq!(
            native_header_columns(&bytes, &options).unwrap()[0].1,
            rendered
        );
        let roundtrip = decode_all_bytes(&bytes, &options).unwrap();
        assert_eq!(roundtrip.schema, decoded.schema);
        assert_eq!(roundtrip.chunks[0].columns, batch.columns);
    }
}

#[test]
fn variant_preserves_binary_header_order() {
    use crate::native::stream_decoder::{BlockBoundary, BlockScanner};
    use crate::native::type_binary::write_binary_type;

    let alternatives =
        ["a", "values"].map(|name| ChType::Tuple(vec![(Some(name.into()), ChType::UInt8)]));
    let ty = ChType::Variant(alternatives.to_vec());
    let mut header = vec![1, b'v'];
    write_binary_type(&mut header, &ty);
    let data = BlockBuilder::new()
        .header(1, 2)
        .raw_bytes(&header)
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[1, 0, 13, 79])
        .build();
    let options = DecodeOptions::default();
    let decoded = decode_all_bytes_binary_types(&data, &options).unwrap();
    assert_eq!(decoded.schema.fields[0].ch_type, ty);
    let variant = as_variant(decoded.chunks[0].column(0));
    for (row, (index, expected)) in [(1, 79), (0, 13)].into_iter().enumerate() {
        assert_eq!(variant.value_position(row), Some((index, 0)));
        let Column::Tuple(tuple) = &variant.variants[index as usize] else {
            panic!("expected Tuple child");
        };
        let Column::UInt8(value) = &tuple.fields[0] else {
            panic!("expected UInt8 field");
        };
        assert_eq!(value.values, [expected]);
    }
    assert!(matches!(
        BlockScanner::new_binary_types(options).scan(&data),
        Ok(BlockBoundary::Complete { consumed, .. }) if consumed == data.len()
    ));
}

#[test]
fn variant_rejects_duplicate_canonical_wire_alternatives() {
    let name = "Variant(Tuple(values UInt8), Tuple(`values` UInt8), UInt8)";
    let data = BlockBuilder::new()
        .header(1, 1)
        .column_header("v", name)
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[1, 13])
        .build();
    assert!(matches!(
        decode_all_bytes(&data, &DecodeOptions::default()),
        Err(DecodeError::UnsupportedType { type_name, .. }) if type_name == name
    ));
}

#[test]
fn variant_compares_enums_by_numeric_value_at_any_depth() {
    for (unsorted, sorted, other) in [
        (
            "Enum8('z' = 2, 'a' = 1)",
            "Enum8('a' = 1, 'z' = 2)",
            "Enum8('m' = 1, 'n' = 2)",
        ),
        (
            "Enum16('z' = 300, 'a' = -500)",
            "Enum16('a' = -500, 'z' = 300)",
            "Enum16('m' = -500, 'n' = 300)",
        ),
        (
            "Enum8('z' = 13, 'c' = -1)",
            "Enum8('c' = -1, 'z' = 13)",
            "Enum8('m' = -1, 'a' = 13)",
        ),
    ] {
        for (prefix, suffix) in [
            ("", ""),
            ("Tuple(", ")"),
            ("Array(", ")"),
            ("Map(String, ", ")"),
            ("Map(", ", UInt8)"),
            ("SimpleAggregateFunction(max, ", ")"),
            ("AggregateFunction(sum, Nullable(", "))"),
            ("Nested(x ", ")"),
            ("JSON(x ", ")"),
            ("Array(Variant(", ", UInt64))"),
        ] {
            let wrap = |ty| format!("{prefix}{ty}{suffix}");
            let (first, second, sorted) = (wrap(unsorted), wrap(other), wrap(sorted));
            let declaration = format!("Variant({second}, {first})");
            let parsed = parse_ch_type(&declaration).unwrap();
            assert_eq!(parsed.to_string(), format!("Variant({first}, {second})"));
            assert_eq!(
                parse_wire_type(&declaration).unwrap().to_string(),
                declaration
            );

            for (left, right) in [(&first, &sorted), (&sorted, &first)] {
                let duplicate = format!("Variant({left}, {right}, UInt64)");
                // Like the server's map, the last spelling supplies the stored type.
                assert_eq!(
                    parse_ch_type(&duplicate).unwrap().to_string(),
                    format!("Variant({right}, UInt64)")
                );
                assert_eq!(parse_wire_type(&duplicate), None, "{duplicate}");
            }
        }
    }
}

#[test]
fn test_parse_variant_normalizes_server_order() {
    assert_eq!(
        parse_ch_type("Variant(UInt64, String, String, Nothing)"),
        Some(ChType::Variant(vec![ChType::String, ChType::UInt64]))
    );
    assert_eq!(
        ChType::Variant(vec![ChType::String, ChType::UInt64]).to_string(),
        "Variant(String, UInt64)"
    );
    assert_eq!(
        parse_ch_type("Variant(Tuple(`z` UInt8), Tuple(b UInt8))")
            .unwrap()
            .to_string(),
        "Variant(Tuple(b UInt8), Tuple(z UInt8))"
    );

    // Direct nullable-like alternatives are forbidden; intrinsic discriminator
    // 255 is Variant's null representation. Nested Nullable remains legal.
    assert_eq!(parse_ch_type("Variant(Nullable(String))"), None);
    assert_eq!(
        parse_ch_type("Variant(LowCardinality(Nullable(String)))"),
        None
    );
    assert_eq!(parse_ch_type("Variant(String, Variant(UInt64))"), None);
    assert_eq!(parse_ch_type("Nullable(Variant(String, UInt64))"), None);
    let low_cardinality_variant = parse_ch_type("LowCardinality(Variant(String, UInt64))").unwrap();
    assert!(unsupported_header_type_name(&low_cardinality_variant).is_some());
    assert_eq!(
        parse_ch_type("Variant(Array(Nullable(String)), UInt64)"),
        Some(ChType::Variant(vec![
            ChType::Array(Box::new(ChType::Nullable(Box::new(ChType::String)))),
            ChType::UInt64,
        ]))
    );
    assert_eq!(parse_ch_type("Variant()"), None);
    assert_eq!(parse_ch_type("Variant(Nothing)"), None);
}

#[test]
fn test_parse_variant_drops_physically_nothing_alternatives() {
    // `SimpleAggregateFunction(anyLast, Nothing)` is physically `Nothing`
    // (pure name decoration), so the server drops it before assigning
    // discriminators, leaving `UInt64` at discriminator 0. A literal-only
    // Nothing check would instead keep it and reorder the discriminators.
    assert_eq!(
        parse_ch_type("Variant(SimpleAggregateFunction(anyLast, Nothing), UInt64)"),
        Some(ChType::Variant(vec![ChType::UInt64]))
    );

    // A chained decoration over Nothing resolves to Nothing through the whole
    // delegate chain and is dropped just the same.
    assert_eq!(
        parse_ch_type(
            "Variant(SimpleAggregateFunction(anyLast, SimpleAggregateFunction(sum, Nothing)), UInt64)"
        ),
        Some(ChType::Variant(vec![ChType::UInt64]))
    );

    // A caller-built `ChType::Variant` that keeps a physically-Nothing SAF
    // alternative is noncanonical: it disagrees with the server's
    // discriminator order, so encode validation (via the shared
    // `unsupported_header_type_name`) must reject it.
    let saf_nothing = ChType::SimpleAggregateFunction {
        func: "anyLast".into(),
        inner: Box::new(ChType::Nothing),
    };
    let noncanonical = ChType::Variant(vec![saf_nothing, ChType::UInt64]);
    assert!(unsupported_header_type_name(&noncanonical).is_some());
}

#[test]
fn test_parse_variant_rejects_more_than_255_raw_parts() {
    // A canonical server header never spells more than 255 alternatives, so a
    // longer top-level list is rejected before any part is parsed, bounding a
    // hostile header's allocation amplification. 256 duplicate `Int8` parts
    // would collapse to one alternative after dedup, but the cap fires first.
    let names = vec!["Int8"; 256].join(", ");
    let type_name = format!("Variant({names})");
    assert_eq!(parse_ch_type(&type_name), None);
    assert_eq!(parse_wire_type(&type_name), None);

    // 255 parts stay within the cap and parse (deduping to a single
    // alternative here).
    let names = vec!["Int8"; 255].join(", ");
    let type_name = format!("Variant({names})");
    assert_eq!(
        parse_ch_type(&type_name),
        Some(ChType::Variant(vec![ChType::Int8]))
    );
}

#[test]
fn test_decode_array_of_variant_hoists_variant_prefix() {
    // Rows: ["user_1", 13] / [NULL]. Array hoists its element Variant's
    // mode prefix ahead of the Array offsets, then the flattened Variant body
    // follows the offsets.
    let data = BlockBuilder::new()
        .header(1, 2)
        .column_header("v", "Array(Variant(String, UInt64))")
        .raw_bytes(&0u64.to_le_bytes())
        .uint64_data(&[2, 3])
        .raw_bytes(&[0, 1, u8::MAX])
        .string_data(&["user_1"])
        .uint64_data(&[13])
        .build();

    let decoded = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let array = match decoded.chunks[0].column(0) {
        Column::Array(column) => column,
        other => panic!("expected Array column, got {other:?}"),
    };
    assert_eq!(array.offsets, vec![0, 2, 3]);
    let variant = as_variant(array.values.as_ref());
    assert_eq!(variant.value_position(0), Some((0, 0)));
    assert_eq!(variant.value_position(1), Some((1, 0)));
    assert_eq!(variant.value_position(2), Some((u8::MAX, 0)));
}

#[test]
fn test_decode_variant_basic_dense_union() {
    // Variant(String, UInt64), rows: NULL, "user_1", 13, "x".
    // Prefix is the fixed-width BASIC mode 0. The body is all discriminators,
    // then the dense String run, then the dense UInt64 run.
    let data = BlockBuilder::new()
        .header(1, 4)
        .column_header("v", "Variant(String, UInt64)")
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[u8::MAX, 0, 1, 0])
        .string_data(&["user_1", "x"])
        .uint64_data(&[13])
        .build();

    assert_eq!(
        block_end(&data, &DecodeOptions::default()).unwrap(),
        Some(data.len())
    );
    let decoded = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    assert_eq!(
        decoded.schema.fields[0].ch_type,
        ChType::Variant(vec![ChType::String, ChType::UInt64])
    );
    let variant = as_variant(decoded.chunks[0].column(0));
    assert_eq!(variant.len(), 4);
    assert_eq!(variant.null_count(), 1);
    assert_eq!(
        variant.layout,
        VariantLayout::Flat {
            type_ids: vec![2, 0, 1, 0],
            offsets: vec![0, 0, 0, 1],
        }
    );
    assert_eq!(variant.value_position(0), Some((u8::MAX, 0)));
    assert_eq!(variant.value_position(1), Some((0, 0)));
    assert_eq!(variant.value_position(2), Some((1, 0)));
    assert_eq!(variant.value_position(3), Some((0, 1)));

    match &variant.variants[0] {
        Column::Utf8(column) => {
            assert_eq!(column.value(0), b"user_1");
            assert_eq!(column.value(1), b"x");
        }
        other => panic!("expected dense String child, got {other:?}"),
    }
    match &variant.variants[1] {
        Column::UInt64(column) => assert_eq!(column.values, vec![13]),
        other => panic!("expected dense UInt64 child, got {other:?}"),
    }
    assert_eq!(variant.nulls.len, 1);
}

#[test]
fn test_decode_variant_zero_rows() {
    // Native's rows gate suppresses the complete Variant payload, including its
    // mode word and alternative prefixes.
    let data = BlockBuilder::new()
        .header(1, 0)
        .column_header("v", "Variant(String, UInt64)")
        .build();
    let decoded = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    assert_eq!(decoded.num_chunks(), 0);
    assert_eq!(
        decoded.schema.fields[0].ch_type,
        ChType::Variant(vec![ChType::String, ChType::UInt64])
    );

    let empty = empty_column(&decoded.schema.fields[0].ch_type);
    let variant = as_variant(&empty);
    assert!(variant.is_empty());
    assert_eq!(variant.variants.len(), 2);
    assert!(variant.variants.iter().all(Column::is_empty));
    assert!(variant.nulls.is_empty());
}

#[test]
fn test_decode_variant_multi_block() {
    let first = BlockBuilder::new()
        .header(1, 2)
        .column_header("v", "Variant(String, UInt64)")
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[0, u8::MAX])
        .string_data(&["user_1"])
        .build();
    let second = BlockBuilder::new()
        .header(1, 2)
        .column_header("v", "Variant(String, UInt64)")
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[1, 0])
        .string_data(&["user_2"])
        .uint64_data(&[79])
        .build();
    let mut data = first;
    data.extend_from_slice(&second);

    let decoded = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    assert_eq!(decoded.num_chunks(), 2);
    assert_eq!(as_variant(decoded.chunks[0].column(0)).null_count(), 1);
    let second = as_variant(decoded.chunks[1].column(0));
    assert_eq!(second.value_position(0), Some((1, 0)));
    assert_eq!(second.value_position(1), Some((0, 0)));
}

#[test]
fn test_decode_variant_uses_nested_arrow_union_above_127_alternatives() {
    let mut names = (1..=ARROW_UNION_MAX_CHILDREN)
        .map(|width| format!("FixedString({width})"))
        .collect::<Vec<_>>();
    names.sort();
    let type_name = format!("Variant({})", names.join(", "));

    // One row selects canonical alternative 0, FixedString(1). Every other
    // dense child has zero rows and therefore no body bytes.
    let data = BlockBuilder::new()
        .header(1, 1)
        .column_header("v", &type_name)
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[0])
        .raw_bytes(b"x")
        .build();
    let decoded = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let variant = as_variant(decoded.chunks[0].column(0));
    match &variant.layout {
        VariantLayout::Nested {
            type_ids,
            offsets,
            groups,
        } => {
            assert_eq!(type_ids, &[0]);
            assert_eq!(offsets, &[0]);
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].type_ids, vec![0]);
            assert_eq!(groups[0].offsets, vec![0]);
        }
        other => panic!("expected nested Arrow union layout, got {other:?}"),
    }
}

#[test]
fn test_variant_layout_supports_all_255_alternatives() {
    let variants = (0..u8::MAX as usize)
        .map(|alternative| {
            let values = if alternative == u8::MAX as usize - 1 {
                vec![13]
            } else {
                Vec::new()
            };
            Column::UInt8(PrimitiveColumn::new(values))
        })
        .collect();
    let variant = crate::column::VariantColumn::try_new(&[u8::MAX - 1, u8::MAX], variants)
        .expect("255 alternatives plus intrinsic NULL must fit");
    assert_eq!(variant.value_position(0), Some((u8::MAX - 1, 0)));
    assert_eq!(variant.value_position(1), Some((u8::MAX, 0)));
    assert_eq!(variant.null_count(), 1);

    let too_many = (0..=u8::MAX)
        .map(|_| Column::UInt8(PrimitiveColumn::new(Vec::new())))
        .collect();
    assert!(crate::column::VariantColumn::try_new(&[], too_many).is_err());
}

#[test]
fn test_variant_rejects_non_native_mode_and_invalid_discriminator() {
    let compact = BlockBuilder::new()
        .header(1, 1)
        .column_header("v", "Variant(String, UInt64)")
        .raw_bytes(&1u64.to_le_bytes())
        .build();
    assert!(matches!(
        decode_all_bytes(&compact, &DecodeOptions::default()),
        Err(DecodeError::InvalidVariant { .. })
    ));

    let invalid = BlockBuilder::new()
        .header(1, 1)
        .column_header("v", "Variant(String, UInt64)")
        .raw_bytes(&0u64.to_le_bytes())
        .raw_bytes(&[2])
        .build();
    assert!(matches!(
        decode_all_bytes(&invalid, &DecodeOptions::default()),
        Err(DecodeError::InvalidVariant { .. })
    ));
    assert!(matches!(
        block_end(&invalid, &DecodeOptions::default()),
        Err(DecodeError::InvalidVariant { .. })
    ));
}
