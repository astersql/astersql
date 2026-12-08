// Copyright 2026 AsterSQL.

use std::io::{Cursor, Read, Write};

use super::{CompressType, DecompressConfig, new_buffer, new_reader};

#[test]
fn invalid_gzip_header_is_rejected_when_reader_is_created() {
    let result = new_reader(
        CompressType::Gzip,
        DecompressConfig::default(),
        Box::new(Cursor::new(b"not a gzip stream".to_vec())),
    );

    assert!(
        result.is_err(),
        "Go gzip.NewReader rejects the invalid header"
    );
}

#[test]
fn gzip_reader_consumes_all_members_like_go() {
    let mut stream = Vec::new();
    for payload in [b"first".as_slice(), b"second".as_slice()] {
        let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        writer.write_all(payload).unwrap();
        stream.extend(writer.finish().unwrap());
    }
    let mut reader = new_reader(
        CompressType::Gzip,
        DecompressConfig::default(),
        Box::new(Cursor::new(stream)),
    )
    .unwrap()
    .unwrap();
    let mut output = Vec::new();
    reader.read_to_end(&mut output).unwrap();
    assert_eq!(output, b"firstsecond");
}

#[test]
fn test_new_reader_commit_c28ed4b() {
    let input = b"closeable decompression reader".repeat(64);
    for compress_type in [CompressType::Gzip, CompressType::Snappy, CompressType::Zstd] {
        let mut buffer = new_buffer(128, compress_type);
        buffer.write_all(&input).unwrap();
        buffer.close().unwrap();

        let mut reader = new_reader(
            compress_type,
            DecompressConfig {
                zstd_decode_concurrency: 2,
            },
            Box::new(Cursor::new(buffer.bytes())),
        )
        .unwrap()
        .unwrap();
        let mut first = [0; 1];
        assert_eq!(reader.read(&mut first).unwrap(), 1);
        assert_eq!(first[0], input[0]);
        reader.close().unwrap();
        assert_eq!(
            reader.read(&mut first).unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }
}
