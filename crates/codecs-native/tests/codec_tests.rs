#![forbid(unsafe_code)]
//! Unit, integration, SREP 3.92, and fuzz tests for `codecs-native`.

use std::io::Cursor;

use codecs_native::bcj::{encode_bcj_x86, BcjX86Decoder};
use codecs_native::deflate::{encode_deflate, encode_zlib};
use codecs_native::delta::{encode_delta, encode_delta_stride, DeltaDecoder, DeltaTable};
use codecs_native::four_by_four::encode_4x4;
use codecs_native::lz4::encode_lz4;
use codecs_native::lzma::{encode_lzma1_raw, encode_lzma2};
use codecs_native::srep::{encode_srep3, SrepDecoder, SrepHeader, SREP_FLAG_FUTURE_LZ_VM};
use codecs_native::zstd::encode_zstd;
use codecs_native::{build_native_stage, build_wrapped_native_stage, DecoderStage, StageError};
use proptest::prelude::*;

#[test]
fn roundtrips_all_standard_native_codecs() {
    let payload: Vec<u8> = (0usize..128 * 1024)
        .map(|i| ((i * 31 + (i >> 5)) & 0xFF) as u8)
        .collect();

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("storing", payload.clone()),
        ("lzma", encode_lzma1_raw(&payload).unwrap()),
        ("lzma2", encode_lzma2(&payload).unwrap()),
        ("zstd", encode_zstd(&payload)),
        ("lz4", encode_lz4(&payload).unwrap()),
        ("zlib", encode_zlib(&payload).unwrap()),
        ("deflate", encode_deflate(&payload).unwrap()),
    ];

    for (method, compressed) in cases {
        let mut stage = build_native_stage(method, &[], 4 * 1024 * 1024)
            .unwrap_or_else(|| panic!("expected native stage for {method}"));
        let mut out = Vec::new();
        let written = stage
            .decode(&mut Cursor::new(&compressed), &mut out)
            .unwrap_or_else(|e| panic!("decode failed for {method}: {e}"));
        assert_eq!(written, payload.len() as u64, "byte count for {method}");
        assert_eq!(out, payload, "payload mismatch for {method}");
    }
}

#[test]
fn parses_real_fg04_srep3_header() {
    // Exact 16-byte SREP header observed at fg-04.bin[35..51]
    let raw: [u8; 16] = [
        0x53, 0x52, 0x45, 0x50, 0x03, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
        0x00,
    ];
    let hdr = SrepHeader::parse(&raw).expect("valid fg-04 SREP3 header");
    assert_eq!(hdr.version, 3);
    assert_eq!(hdr.flags, 0x0100);
    assert_eq!(hdr.base_len, 0);
    assert_eq!(hdr.chunk_size, 8 * 1024 * 1024);
}

#[test]
fn srep3_long_range_dedup_and_spill_window_roundtrip() {
    let chunk_a: Vec<u8> = (0usize..65_536).map(|i| ((i * 17) & 0xFF) as u8).collect();
    let chunk_b: Vec<u8> = (0usize..32_768).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    let mut payload = Vec::new();
    for _ in 0..4 {
        payload.extend_from_slice(&chunk_a);
        payload.extend_from_slice(&chunk_b);
    }

    let compressed = encode_srep3(&payload, 32, 512 * 1024);
    assert!(
        compressed.len() < payload.len() / 2,
        "expected SREP deduplication shrink: {} vs {}",
        compressed.len(),
        payload.len()
    );

    // 1. In-memory window
    let mut dec_mem = SrepDecoder::new(2 * 1024 * 1024);
    let mut out_mem = Vec::new();
    let n = dec_mem
        .decode(&mut Cursor::new(&compressed), &mut out_mem)
        .unwrap();
    assert_eq!(n, payload.len() as u64);
    assert!(!dec_mem.last_run_spilled());
    assert_eq!(out_mem, payload);

    // 2. Tiny RAM budget -> forces disk spill window
    let mut dec_spill = SrepDecoder::new(16 * 1024);
    let mut out_spill = Vec::new();
    let n2 = dec_spill
        .decode(&mut Cursor::new(&compressed), &mut out_spill)
        .unwrap();
    assert_eq!(n2, payload.len() as u64);
    assert!(dec_spill.last_run_spilled());
    assert_eq!(out_spill, payload);
}

#[test]
fn srep3_overlapping_match_and_literal_only_block() {
    // Hand-craft a valid SREP 3.92 stream with:
    // - header: version=3, flags=0, base_len=4, chunk_size=65536
    // - block 0: 4 literals "ABCD" followed by overlapping match offset=4, len=12 -> "ABCDABCDABCDABCD"
    let hdr = SrepHeader {
        version: 3,
        flags: 0,
        base_len: 4,
        chunk_size: 65536,
    };
    let mut stream = Vec::new();
    stream.extend_from_slice(&hdr.to_bytes());
    // stat_size = 12 (1 record), header_size = 0, compr_size = 4
    stream.extend_from_slice(&12u32.to_le_bytes());
    stream.extend_from_slice(&0u32.to_le_bytes());
    stream.extend_from_slice(&4u32.to_le_bytes());
    // record: lit_len=4, offset=4, match_len=12
    stream.extend_from_slice(&4u32.to_le_bytes());
    stream.extend_from_slice(&4u32.to_le_bytes());
    stream.extend_from_slice(&12u32.to_le_bytes());
    stream.extend_from_slice(b"ABCD");
    // block 1: literal-only block (stat=0, header=0, compr=3)
    stream.extend_from_slice(&0u32.to_le_bytes());
    stream.extend_from_slice(&0u32.to_le_bytes());
    stream.extend_from_slice(&3u32.to_le_bytes());
    stream.extend_from_slice(b"XYZ");
    // EOF sentinel
    stream.extend_from_slice(&[0u8; 12]);

    let mut dec = SrepDecoder::new(1024 * 1024);
    let mut out = Vec::new();
    dec.decode(&mut Cursor::new(&stream), &mut out).unwrap();
    assert_eq!(&out, b"ABCDABCDABCDABCDXYZ");
}

#[test]
fn srep3_unsupported_mode_flags_and_corrupt_offset_errors() {
    // Method chain srep:m5f must return None from build_native_stage so pipeline routes to shim.
    assert!(build_native_stage("srep", &["m5f".to_owned(), "l512".to_owned()], 1024 * 1024).is_none());

    // Stream with SREP_FLAG_FUTURE_LZ_VM must return UnsupportedMode { fallback_eligible: true }.
    let hdr = SrepHeader {
        version: 3,
        flags: SREP_FLAG_FUTURE_LZ_VM,
        base_len: 32,
        chunk_size: 65536,
    };
    let mut dec = SrepDecoder::new(65536);
    let err = dec
        .decode(&mut Cursor::new(&hdr.to_bytes()), &mut Vec::new())
        .unwrap_err();
    assert!(matches!(
        err,
        StageError::UnsupportedMode {
            fallback_eligible: true,
            ..
        }
    ));

    // Corrupt offset > window_len must return CorruptStream, never panic.
    let valid_hdr = SrepHeader {
        version: 3,
        flags: 0,
        base_len: 4,
        chunk_size: 65536,
    };
    let mut bad = Vec::new();
    bad.extend_from_slice(&valid_hdr.to_bytes());
    bad.extend_from_slice(&12u32.to_le_bytes());
    bad.extend_from_slice(&0u32.to_le_bytes());
    bad.extend_from_slice(&4u32.to_le_bytes());
    bad.extend_from_slice(&4u32.to_le_bytes());
    bad.extend_from_slice(&999u32.to_le_bytes()); // invalid offset!
    bad.extend_from_slice(&8u32.to_le_bytes());
    bad.extend_from_slice(b"ABCD");
    let err2 = dec
        .decode(&mut Cursor::new(&bad), &mut Vec::new())
        .unwrap_err();
    assert!(matches!(err2, StageError::CorruptStream { .. }));
}

#[test]
fn delta_multi_table_and_stride_roundtrip_and_bounds_safety() {
    let mut payload = vec![0u8; 4096];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i * 5 + (i >> 2)) & 0xFF) as u8;
    }

    // 1. Multi-table differential block (width=4 and width=1 regions)
    let tables = [
        DeltaTable {
            start: 0,
            len: 2048,
            width: 4,
        },
        DeltaTable {
            start: 2048,
            len: 2048,
            width: 1,
        },
    ];
    let encoded = encode_delta(&payload, &tables).unwrap();
    let mut dec = DeltaDecoder::default();
    let mut out = Vec::new();
    let n = dec.decode(&mut Cursor::new(&encoded), &mut out).unwrap();
    assert_eq!(n, payload.len() as u64);
    assert_eq!(out, payload);

    // 2. Fixed-stride round-trip (`delta:4`)
    let enc_stride = encode_delta_stride(&payload, 4).unwrap();
    let mut dec_stride = build_native_stage("delta", &["4".to_owned()], 1024).unwrap();
    let mut out2 = Vec::new();
    dec_stride
        .decode(&mut Cursor::new(&enc_stride), &mut out2)
        .unwrap();
    assert_eq!(out2, payload);

    // 3. Corrupt table bounds & oversized block rejection
    let mut bad_oob = Vec::new();
    bad_oob.extend_from_slice(&16u32.to_le_bytes()); // block_size=16
    bad_oob.extend_from_slice(&1u32.to_le_bytes()); // table_count=1
    bad_oob.extend_from_slice(&10u32.to_le_bytes()); // start=10
    bad_oob.extend_from_slice(&32u32.to_le_bytes()); // len=32 (> 16!)
    bad_oob.extend_from_slice(&4u32.to_le_bytes());
    bad_oob.extend_from_slice(&[0u8; 16]);
    assert!(matches!(
        dec.decode(&mut Cursor::new(&bad_oob), &mut Vec::new()),
        Err(StageError::CorruptStream { .. })
    ));

    let mut huge = Vec::new();
    huge.extend_from_slice(&u32::MAX.to_le_bytes());
    huge.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        dec.decode(&mut Cursor::new(&huge), &mut Vec::new()),
        Err(StageError::LimitExceeded { .. })
    ));
}

#[test]
fn bcj_x86_and_4x4_chunk_framing_roundtrip() {
    // 1. x86 BCJ (`exe`) round-trip with E8/E9 instructions
    let mut code = vec![0x90u8; 4096];
    for pos in (16..4000).step_by(37) {
        code[pos] = if (pos & 1) == 0 { 0xE8 } else { 0xE9 };
        let disp: i32 = -120;
        code[pos + 1..pos + 5].copy_from_slice(&disp.to_le_bytes());
    }
    let bcj_enc = encode_bcj_x86(&code);
    let mut bcj_dec = BcjX86Decoder;
    let mut bcj_out = Vec::new();
    bcj_dec
        .decode(&mut Cursor::new(&bcj_enc), &mut bcj_out)
        .unwrap();
    assert_eq!(bcj_out, code);

    // 2. 4x4:lz4 with both compressible and incompressible (stored flag) chunks
    let mut mixed = vec![0x42u8; 16 * 1024];
    for i in 0usize..8192 {
        // Pseudo-random incompressible chunk
        let v = (i.wrapping_mul(2_654_435_761) >> 16) & 0xFF;
        mixed.push(v as u8);
    }
    let framed = encode_4x4(&mixed, 8 * 1024, encode_lz4).unwrap();
    let mut dec_4x4 =
        build_wrapped_native_stage("lz4", &[], Some("4x4"), 1024 * 1024).unwrap();
    let mut out = Vec::new();
    let n = dec_4x4
        .decode(&mut Cursor::new(&framed), &mut out)
        .unwrap();
    assert_eq!(n, mixed.len() as u64);
    assert_eq!(out, mixed);

    // 3. 4x4:zstd multi-chunk round-trip
    let framed_zstd = encode_4x4(&mixed, 4096, |c| Ok(encode_zstd(c))).unwrap();
    let mut dec_4x4_zstd =
        build_wrapped_native_stage("zstd", &[], Some("4x4"), 1024 * 1024).unwrap();
    let mut out_zstd = Vec::new();
    dec_4x4_zstd
        .decode(&mut Cursor::new(&framed_zstd), &mut out_zstd)
        .unwrap();
    assert_eq!(out_zstd, mixed);
}

proptest! {
    #[test]
    fn fuzz_srep_decoder_never_panics(data in proptest::collection::vec(any::<u8>(), 0..1024)) {
        let mut dec = SrepDecoder::new(64 * 1024);
        let _ = dec.decode(&mut Cursor::new(&data), &mut Vec::new());
    }

    #[test]
    fn fuzz_delta_decoder_never_panics(data in proptest::collection::vec(any::<u8>(), 0..1024)) {
        let mut dec = DeltaDecoder::default();
        let _ = dec.decode(&mut Cursor::new(&data), &mut Vec::new());
    }
}

#[test]
fn srep_m3yf_routes_natively_while_vm_flags_use_shim() {
    assert!(codecs_native::is_natively_supported_srep(&[
        "m3yf".to_owned()
    ]));
    assert!(codecs_native::is_natively_supported_srep(&[
        "m3f".to_owned(),
        "l256".to_owned()
    ]));
    assert!(!codecs_native::is_natively_supported_srep(&[
        "m5f".to_owned()
    ]));
    assert!(!codecs_native::is_natively_supported_srep(&[
        "vmem".to_owned()
    ]));
    assert!(build_native_stage("srep", &["m3yf".to_owned()], 4 * 1024 * 1024).is_some());
}
