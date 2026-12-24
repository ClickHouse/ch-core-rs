use super::*;

#[test]
fn test_decode_fixed_string() {
    let data = BlockBuilder::new()
        .header(1, 2)
        .column_header("fs", "FixedString(3)")
        .raw_bytes(b"abcdef")
        .build();

    let cb = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let batch = &cb.chunks[0];
    match batch.column(0) {
        Column::FixedBinary(c) => {
            assert_eq!(c.len(), 2);
            assert_eq!(c.value(0), b"abc");
            assert_eq!(c.value(1), b"def");
        }
        _ => panic!("expected FixedBinary"),
    }
}

#[test]
fn test_decode_string() {
    let data = BlockBuilder::new()
        .header(1, 3)
        .column_header("s", "String")
        .string_data(&["hello", "", "world!"])
        .build();

    let cb = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let batch = &cb.chunks[0];
    match batch.column(0) {
        Column::Utf8(c) => {
            assert_eq!(c.len(), 3);
            assert_eq!(c.value(0), b"hello");
            assert_eq!(c.value(1), b"");
            assert_eq!(c.value(2), b"world!");
        }
        _ => panic!("expected Utf8"),
    }
}

#[test]
fn test_decode_string_multi_row_roundtrip() {
    // Exercise the slice-borrowing string path over many rows, including
    // empty strings, multi-byte UTF-8, and a length that crosses the
    // single-byte varint boundary (>= 128 bytes -> two-byte prefix).
    let long = "x".repeat(200);
    let values = [
        "user_1",
        "",
        "user_2",
        "naive_caf\u{00e9}", // multi-byte UTF-8
        long.as_str(),
        "13",
    ];
    let data = BlockBuilder::new()
        .header(1, values.len())
        .column_header("s", "String")
        .string_data(&values)
        .build();

    let cb = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let batch = &cb.chunks[0];
    match batch.column(0) {
        Column::Utf8(c) => {
            assert_eq!(c.len(), values.len());
            for (i, v) in values.iter().enumerate() {
                assert_eq!(c.value(i), v.as_bytes());
            }
            // Offsets are monotonic and cover exactly the data buffer.
            assert_eq!(*c.offsets.last().unwrap() as usize, c.data.len());
        }
        _ => panic!("expected Utf8"),
    }
}

#[test]
fn test_decode_nullable_string_roundtrip() {
    // Nullable(String): null map then the string payload. The null rows
    // still carry a (here empty) value on the wire.
    let data = BlockBuilder::new()
        .header(1, 3)
        .column_header("s", "Nullable(String)")
        .null_map(&[false, true, false])
        .string_data(&["user_1", "", "user_2"])
        .build();

    let cb = decode_all_bytes(&data, &DecodeOptions::default()).unwrap();
    let batch = &cb.chunks[0];
    match batch.column(0) {
        Column::Utf8(c) => {
            assert_eq!(c.len(), 3);
            assert_eq!(c.null_count(), 1);
            assert_eq!(c.value(0), b"user_1");
            assert_eq!(c.value(2), b"user_2");
        }
        _ => panic!("expected Utf8"),
    }
}

#[test]
fn test_fixed_string_zero_width_rejected() {
    // FixedString(0) is not a valid ClickHouse type and cannot be
    // represented in the width * num_rows buffer, so it parses to None and
    // decoding reports UnsupportedType rather than an inconsistent column.
    assert_eq!(parse_ch_type("FixedString(0)"), None);
    assert_eq!(
        parse_ch_type("FixedString(1)"),
        Some(ChType::FixedString(1))
    );

    let data = BlockBuilder::new()
        .header(1, 1)
        .column_header("fs", "FixedString(0)")
        .build();
    assert!(matches!(
        decode_all_bytes(&data, &DecodeOptions::default()),
        Err(DecodeError::UnsupportedType { .. })
    ));
}

#[test]
fn test_wide_string_lookahead_reserves_exact_capacity() {
    // 8192 rows of 1 KiB strings (~8 MiB > LARGE_STRING_DATA_BYTES = 1 MiB)
    // trigger the one-shot tail scan at row 8 when initial capacity (8192) is
    // exhausted, leaving trailing slack < 64 instead of geometric doubling.
    let num_rows = 8192usize;
    let wide = "u".repeat(1024);
    let mut block = BlockBuilder::new()
        .header(1, num_rows)
        .column_header("payload", "String")
        .build();
    for _ in 0..num_rows {
        write_varint(&mut block, wide.len() as u64);
        block.extend_from_slice(wide.as_bytes());
    }

    let mut reader = ByteReader::new(&block);
    let batch = decode_next_block(&mut reader, &DecodeOptions::default())
        .unwrap()
        .expect("block");
    assert_eq!(reader.remaining(), 0);
    let Column::Utf8(col) = batch.column(0) else {
        panic!("expected Utf8");
    };
    assert_eq!(col.len(), num_rows);
    assert_eq!(col.data.len(), num_rows * 1024);
    assert!(
        col.data.capacity() - col.data.len() < WIDE_STRING_VALUE_BYTES,
        "expected tight lookahead reservation, got len={} cap={}",
        col.data.len(),
        col.data.capacity()
    );
    assert_eq!(col.value(0), wide.as_bytes());
    assert_eq!(col.value(num_rows - 1), wide.as_bytes());

    // Reusing a ColBatch via decode_next_block_into hits exact capacity on the
    // first block and reuses the same buffers without reallocating on the second.
    let mut reused = ColBatch::default();
    let mut r1 = ByteReader::new(&block);
    assert!(decode_next_block_into(&mut r1, &DecodeOptions::default(), &mut reused).unwrap());
    let (data_ptr, data_cap, offsets_ptr, offsets_cap) = match reused.column(0) {
        Column::Utf8(c) => (
            c.data.as_ptr(),
            c.data.capacity(),
            c.offsets.as_ptr(),
            c.offsets.capacity(),
        ),
        _ => panic!("expected Utf8"),
    };
    assert!(data_cap - num_rows * 1024 < WIDE_STRING_VALUE_BYTES);

    let mut r2 = ByteReader::new(&block);
    assert!(decode_next_block_into(&mut r2, &DecodeOptions::default(), &mut reused).unwrap());
    match reused.column(0) {
        Column::Utf8(c) => {
            assert_eq!(c.data.as_ptr(), data_ptr);
            assert_eq!(c.data.capacity(), data_cap);
            assert_eq!(c.offsets.as_ptr(), offsets_ptr);
            assert_eq!(c.offsets.capacity(), offsets_cap);
        }
        _ => panic!("expected Utf8"),
    }
}

#[test]
fn test_wide_string_lookahead_empty_and_mixed_strings() {
    // Empty strings never exceed initial value_capacity (1 byte per row), and
    // mixed empty + wide strings reserve exact total byte count.
    let empty_rows = 8192usize;
    let mut empty_block = BlockBuilder::new()
        .header(1, empty_rows)
        .column_header("s", "String")
        .build();
    empty_block.resize(empty_block.len() + empty_rows, 0x00);

    let cb = decode_all_bytes(&empty_block, &DecodeOptions::default()).unwrap();
    let Column::Utf8(empty_col) = cb.chunks[0].column(0) else {
        panic!("expected Utf8");
    };
    assert_eq!(empty_col.len(), empty_rows);
    assert!(empty_col.data.is_empty());

    let mixed_rows = 4096usize;
    let wide = "m".repeat(512);
    let mut mixed_block = BlockBuilder::new()
        .header(1, mixed_rows)
        .column_header("s", "String")
        .build();
    for row in 0..mixed_rows {
        if row % 2 == 0 {
            mixed_block.push(0);
        } else {
            write_varint(&mut mixed_block, wide.len() as u64);
            mixed_block.extend_from_slice(wide.as_bytes());
        }
    }
    let cb = decode_all_bytes(&mixed_block, &DecodeOptions::default()).unwrap();
    let Column::Utf8(mixed_col) = cb.chunks[0].column(0) else {
        panic!("expected Utf8");
    };
    assert_eq!(mixed_col.len(), mixed_rows);
    assert_eq!(mixed_col.data.len(), (mixed_rows / 2) * 512);
    assert!(mixed_col.data.capacity() - mixed_col.data.len() < WIDE_STRING_VALUE_BYTES);
    assert_eq!(mixed_col.value(0), b"");
    assert_eq!(mixed_col.value(1), wide.as_bytes());
}

#[test]
fn test_wide_string_lookahead_preserves_eof_and_overflow_errors() {
    let num_rows = 2048usize;
    let wide = vec![b'k'; 1024];

    // Build a >1 MiB String block whose final row payload or varint prefix is
    // truncated: lookahead scan must surface UnexpectedEof.
    let mut full = BlockBuilder::new()
        .header(1, num_rows)
        .column_header("s", "String")
        .build();
    for _ in 0..num_rows {
        write_varint(&mut full, wide.len() as u64);
        full.extend_from_slice(&wide);
    }

    // Truncated inside final payload.
    let truncated_payload = &full[..full.len() - 13];
    let err = decode_next_block(
        &mut ByteReader::new(truncated_payload),
        &DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));

    // Truncated inside final varint length prefix (1024 encodes as 2 bytes).
    let truncated_varint = &full[..full.len() - wide.len() - 1];
    let err = decode_next_block(
        &mut ByteReader::new(truncated_varint),
        &DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof));

    // An oversized string length inside the tail scan that overflows i32::MAX
    // must report InvalidData (fatal), not UnexpectedEof, even though <2 GiB of
    // input bytes remain after it.
    let rows_with_overflow = 16usize;
    let mut overflow_block = BlockBuilder::new()
        .header(1, rows_with_overflow)
        .column_header("s", "String")
        .build();
    // Row 0 exhausts initial capacity (16 bytes) with a >= 64-byte string.
    write_varint(&mut overflow_block, 128);
    overflow_block.extend_from_slice(&[b'a'; 128]);
    // Row 1 declares i32::MAX bytes, overflowing `128 + i32::MAX` in i32.
    write_varint(&mut overflow_block, i32::MAX as u64);
    // Keep >= LARGE_STRING_DATA_BYTES remaining so the lookahead branch runs.
    overflow_block.resize(overflow_block.len() + LARGE_STRING_DATA_BYTES + 79, 0);

    let err = decode_next_block(
        &mut ByteReader::new(&overflow_block),
        &DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, DecodeError::Io(ref e) if e.kind() == io::ErrorKind::InvalidData));
}
