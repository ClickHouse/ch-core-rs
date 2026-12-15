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
fn decode_large_string_column() {
    let long = "wide".repeat(256);
    let wide = ["", long.as_str(), "user_1", long.as_str()].repeat(2048);
    for prefix in [&[][..], &[""; 8][..]] {
        let values = [prefix, &wide].concat();
        let data = BlockBuilder::new()
            .header(1, values.len())
            .column_header("s", "String")
            .string_data(&values)
            .build();

        let batch = decode_next_block(&mut ByteReader::new(&data), &DecodeOptions::default())
            .unwrap()
            .unwrap();
        let Column::Utf8(column) = batch.column(0) else {
            panic!("expected Utf8");
        };
        assert_eq!(column.len(), values.len());
        assert_eq!(column.data.len(), (2 * long.len() + 6) * 2048);
        assert!(column.data.capacity() - column.data.len() < 64);
        for (row, value) in values.iter().enumerate() {
            assert_eq!(column.value(row), value.as_bytes());
        }
    }
}

#[test]
fn decode_string_columns_without_payload_bytes() {
    for rows in [0, 8192] {
        let data = BlockBuilder::new()
            .header(1, rows)
            .column_header("s", "String")
            .string_data(&vec![""; rows])
            .build();

        let batch = decode_next_block(&mut ByteReader::new(&data), &DecodeOptions::default())
            .unwrap()
            .unwrap();
        let Column::Utf8(column) = batch.column(0) else {
            panic!("expected Utf8");
        };
        assert_eq!(column.offsets, vec![0; rows + 1]);
        assert!(column.data.is_empty());
    }
}

#[test]
fn truncated_string_prefix_and_payload_report_unexpected_eof() {
    use crate::native::stream_decoder::StreamDecoder;

    let first = "x".repeat(64);
    let wide = "wide".repeat(1 << 18);
    let value = "x".repeat(1024);
    // The extra first value triggers lookahead before the truncated value.
    for leading in [&[wide.as_str()][..], &[first.as_str(), wide.as_str()][..]] {
        let mut block = BlockBuilder::new()
            .header(1, leading.len() + 1)
            .column_header("s", "String")
            .string_data(leading);
        let body_start = block.buf.len();
        // A non-minimal varint encoding of 1024 still decodes.
        block = block.raw_bytes(&[0x80, 0x88, 0]);
        let data = block.raw_bytes(value.as_bytes()).build();

        for cut in [body_start + 1, body_start + 3 + 512] {
            let decode = decode_next_block(
                &mut ByteReader::new(&data[..cut]),
                &DecodeOptions::default(),
            );
            assert!(
                matches!(decode, Err(DecodeError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
            );

            let mut stream = StreamDecoder::new(DecodeOptions::default());
            assert!(stream.feed(&data[..cut]).unwrap().is_empty());
            assert!(
                matches!(stream.finish(), Err(DecodeError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
            );

            let mut stream = StreamDecoder::new(DecodeOptions::default());
            assert!(stream.feed(&data[..cut]).unwrap().is_empty());
            let batches = stream.feed(&data[cut..]).unwrap();
            let Column::Utf8(column) = batches[0].column(0) else {
                panic!("expected Utf8");
            };
            assert_eq!(column.len(), leading.len() + 1);
            for (row, entry) in leading.iter().enumerate() {
                assert_eq!(column.value(row), entry.as_bytes());
            }
            assert_eq!(column.value(leading.len()), value.as_bytes());
        }
    }
}

#[test]
fn string_lookahead_rejects_i32_offset_overflow() {
    let wide = "x".repeat(64);
    let padding = vec![0; 1 << 20];
    let block = BlockBuilder::new()
        .string_data(&[&wide])
        .raw_bytes(&[0x80, 0x80, 0x80, 0x80, 0x08])
        .raw_bytes(&padding)
        .build();

    let mut reader = ByteReader::new(&block);
    let error = decode_string_data(&mut reader, 2).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "String column chunk exceeds 2 GiB (i32 offset overflow)"
    );
    // The lookahead found the error before the copy loop reached the prefix.
    assert_eq!(reader.position(), 1 + wide.len());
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
