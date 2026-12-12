#![forbid(unsafe_code)]
//! Synthetic round-trip, Zip-Slip, and adversarial fuzzing tests for `arc-parser`.

use arc_parser::{
    encode_vlq, Archive, ArchiveBuilder, ArcIni, BlockType, BuilderFile, ParseError, SafeRelPath,
    SolidBlockSpec, FREEARC_MAGIC, MAX_METADATA_ORIG_SIZE,
};
use proptest::prelude::*;

#[test]
fn roundtrips_multi_block_storing_and_lzma_metadata() {
    for use_lzma in [false, true] {
        let mut builder = ArchiveBuilder::new().with_lzma_metadata(use_lzma);
        builder.add_solid_block(SolidBlockSpec {
            compressor: "storing".to_owned(),
            payload: b"hello-world".to_vec(),
            files: vec![
                BuilderFile {
                    path: SafeRelPath::parse("bin/readme.txt").unwrap(),
                    orig_size: 5,
                    mtime: 1_700_000_000,
                    is_dir: false,
                    crc32: crc32fast::hash(b"hello"),
                },
                BuilderFile {
                    path: SafeRelPath::parse("bin/world.txt").unwrap(),
                    orig_size: 6,
                    mtime: 1_700_000_001,
                    is_dir: false,
                    crc32: crc32fast::hash(b"-world"),
                },
            ],
        });
        builder.add_solid_block(SolidBlockSpec {
            compressor: "xtool:mzlib+srep:m3f+lolz:dt:d64m".to_owned(),
            payload: vec![0xAA; 128],
            files: vec![BuilderFile {
                path: SafeRelPath::parse("assets/pack.rpf").unwrap(),
                orig_size: 4096,
                mtime: 1_700_000_002,
                is_dir: false,
                crc32: 0x1234_5678,
            }],
        });

        let bytes = builder.build();
        let archive = Archive::parse_bytes(&bytes, None).expect("parse synthetic archive");
        assert_eq!(archive.solid_blocks.len(), 2);
        assert_eq!(archive.entries.len(), 3);
        assert_eq!(archive.entries[0].path.as_str(), "bin/readme.txt");
        assert_eq!(archive.entries[0].offset_in_block, 0);
        assert_eq!(archive.entries[1].path.as_str(), "bin/world.txt");
        assert_eq!(archive.entries[1].offset_in_block, 5);
        assert_eq!(archive.entries[2].path.as_str(), "assets/pack.rpf");
        assert_eq!(archive.entries[2].solid_block_index, 1);

        let summary = archive.summary();
        assert_eq!(summary.file_count, 3);
        assert_eq!(summary.total_uncompressed_bytes, 5 + 6 + 4096);
        assert_eq!(summary.native_codecs, vec!["srep", "storing"]);
        assert_eq!(summary.shim_codecs, vec!["lolz", "xtool"]);
    }
}

#[test]
fn rejects_truncated_and_corrupt_archives() {
    assert!(matches!(
        Archive::parse_bytes(&[], None),
        Err(ParseError::InvalidFormat(_))
    ));
    assert!(matches!(
        Archive::parse_bytes(b"NOT_ARC_1234567890", None),
        Err(ParseError::InvalidFormat(_))
    ));

    let mut builder = ArchiveBuilder::new();
    builder.add_solid_block(SolidBlockSpec {
        compressor: "storing".to_owned(),
        payload: b"payload".to_vec(),
        files: vec![BuilderFile {
            path: SafeRelPath::parse("a.bin").unwrap(),
            orig_size: 7,
            mtime: 1,
            is_dir: false,
            crc32: crc32fast::hash(b"payload"),
        }],
    });
    let valid = builder.build();
    for cut in [8usize, 16, valid.len() / 2, valid.len() - 5, valid.len() - 1] {
        assert!(
            Archive::parse_bytes(&valid[..cut], None).is_err(),
            "truncated archive at {cut} unexpectedly parsed"
        );
    }
}

#[test]
fn rejects_metadata_bomb_orig_size() {
    let mut crafted = Vec::new();
    crafted.extend_from_slice(&FREEARC_MAGIC);
    crafted.extend_from_slice(&[0x00, 0x00, 0x06, 0x07]);
    // Footer descriptor claiming orig_size > MAX_METADATA_ORIG_SIZE
    crafted.extend_from_slice(&FREEARC_MAGIC);
    encode_vlq(BlockType::Footer.to_u64(), &mut crafted);
    crafted.extend_from_slice(b"lzma\0");
    encode_vlq(MAX_METADATA_ORIG_SIZE + 1, &mut crafted);
    encode_vlq(4, &mut crafted);
    crafted.extend_from_slice(&[0u8; 8]);

    let err = Archive::parse_bytes(&crafted, None).unwrap_err();
    assert!(
        matches!(err, ParseError::LimitExceeded(_)),
        "expected LimitExceeded, got {err:?}"
    );
}

#[test]
fn rejects_zip_slip_crafted_inside_dir_block() {
    // Craft raw archive whose DIR_BLOCK contains `../../etc/passwd`
    let mut builder = ArchiveBuilder::new();
    builder.add_solid_block(SolidBlockSpec {
        compressor: "storing".to_owned(),
        payload: b"evil".to_vec(),
        files: vec![BuilderFile {
            path: SafeRelPath::parse("safe_placeholder").unwrap(),
            orig_size: 4,
            mtime: 1,
            is_dir: false,
            crc32: crc32fast::hash(b"evil"),
        }],
    });
    let mut bytes = builder.build();
    let needle = b"safe_placeholder";
    let pos = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("find placeholder");
    bytes[pos..pos + needle.len()].copy_from_slice(b"../../etc/passwd");

    let err = Archive::parse_bytes(&bytes, None).unwrap_err();
    assert!(
        matches!(err, ParseError::UnsafePath(_)),
        "expected UnsafePath, got {err:?}"
    );
}

#[test]
fn resolves_arc_ini_overrides_on_parsed_archive() {
    let ini = ArcIni::parse(
        r"
[External compressor:custom_filter]
unpackcmd = custom.exe -d <stdin> <stdout>
",
    )
    .unwrap();
    let mut builder = ArchiveBuilder::new();
    builder.add_solid_block(SolidBlockSpec {
        compressor: "custom_filter+srep:m3f+lzma".to_owned(),
        payload: vec![1, 2, 3, 4],
        files: vec![BuilderFile {
            path: SafeRelPath::parse("test.dat").unwrap(),
            orig_size: 4,
            mtime: 1,
            is_dir: false,
            crc32: 0,
        }],
    });
    let bytes = builder.build();
    let arc = Archive::parse_bytes(&bytes, Some(&ini)).unwrap();
    let summary = arc.summary();
    assert_eq!(summary.native_codecs, vec!["lzma", "srep"]);
    assert_eq!(summary.shim_codecs, vec!["custom_filter"]);
}

proptest! {
    #[test]
    fn fuzz_arbitrary_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let _ = Archive::parse_bytes(&data, None);
    }

    #[test]
    fn fuzz_mutated_valid_archive_never_panics(
        idx in 0usize..512,
        xor_mask in 1u8..=255
    ) {
        let mut builder = ArchiveBuilder::new().with_lzma_metadata(true);
        builder.add_solid_block(SolidBlockSpec {
            compressor: "lzma".to_owned(),
            payload: vec![0x55; 32],
            files: vec![BuilderFile {
                path: SafeRelPath::parse("f.bin").unwrap(),
                orig_size: 32,
                mtime: 42,
                is_dir: false,
                crc32: 0,
            }],
        });
        let mut bytes = builder.build();
        let target = idx % bytes.len();
        bytes[target] ^= xor_mask;
        let _ = Archive::parse_bytes(&bytes, None);
    }
}
