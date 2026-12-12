#![forbid(unsafe_code)]
//! Deterministic synthetic FreeArc (`.arc` / `.bin`) archive builder for tests and benchmarks.

use std::collections::BTreeMap;

use lzma_rust2::{LZMAOptions, LZMAWriter};

use crate::format::{BlockType, FREEARC_MAGIC};
use crate::security::SafeRelPath;
use crate::vlq::encode_vlq;

/// Single file or directory specification for [`ArchiveBuilder`].
#[derive(Debug, Clone)]
pub struct BuilderFile {
    /// Validated relative path inside the archive.
    pub path: SafeRelPath,
    /// Uncompressed file size in bytes.
    pub orig_size: u64,
    /// Unix timestamp.
    pub mtime: u32,
    /// True for a directory entry.
    pub is_dir: bool,
    /// Uncompressed IEEE CRC32.
    pub crc32: u32,
}

/// A solid block specification containing its compressed payload and contained entries.
#[derive(Debug, Clone)]
pub struct SolidBlockSpec {
    /// FreeArc compressor method string (e.g., `"storing"`, `"lzma"`, `"deflate+srep+lz4"`).
    pub compressor: String,
    /// Compressed solid block bytes.
    pub payload: Vec<u8>,
    /// Files packed sequentially inside `payload`.
    pub files: Vec<BuilderFile>,
}

/// Builds deterministic FreeArc `.bin` archives matching the real FreeArc wire layout.
#[derive(Debug, Default)]
pub struct ArchiveBuilder {
    solid_blocks: Vec<SolidBlockSpec>,
    compress_metadata_lzma: bool,
}

impl ArchiveBuilder {
    /// Creates a new archive builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables raw-LZMA1 (`lzma:mfbt4:d1m`) compression for `DIR_BLOCK` and `FOOTER_BLOCK`.
    #[must_use]
    pub fn with_lzma_metadata(mut self, enabled: bool) -> Self {
        self.compress_metadata_lzma = enabled;
        self
    }

    /// Appends a solid block to the archive.
    pub fn add_solid_block(&mut self, block: SolidBlockSpec) {
        self.solid_blocks.push(block);
    }

    /// Serializes a complete FreeArc `.bin` archive byte vector.
    #[must_use]
    pub fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        // 8-byte archive header.
        let arc_hdr: [u8; 8] = [
            FREEARC_MAGIC[0],
            FREEARC_MAGIC[1],
            FREEARC_MAGIC[2],
            FREEARC_MAGIC[3],
            0x00,
            0x00,
            0x06,
            0x07,
        ];
        out.extend_from_slice(&arc_hdr);

        // DESCR_BLOCK descriptor immediately following the 8-byte header.
        let descr_crc = crc32fast::hash(&arc_hdr);
        write_block_descriptor(&mut out, BlockType::Descr, "storing", 8, 8, descr_crc);

        // Write solid block payloads sequentially and record their offsets.
        let mut block_offsets = Vec::with_capacity(self.solid_blocks.len());
        for sb in &self.solid_blocks {
            let off = out.len() as u64;
            block_offsets.push(off);
            out.extend_from_slice(&sb.payload);
        }

        // Build DIR_BLOCK raw bytes.
        let dir_block_off = out.len() as u64;
        let dir_raw = self.encode_dir_block(dir_block_off, &block_offsets);
        let (dir_comp_name, dir_payload) = self.encode_meta(&dir_raw);
        let dir_crc = crc32fast::hash(&dir_payload);
        out.extend_from_slice(&dir_payload);
        write_block_descriptor(
            &mut out,
            BlockType::Dir,
            &dir_comp_name,
            dir_raw.len() as u64,
            dir_payload.len() as u64,
            dir_crc,
        );

        // Build FOOTER_BLOCK raw bytes referencing DESCR_BLOCK and DIR_BLOCK.
        let ft_payload_off = out.len() as u64;
        let mut ft_raw = Vec::new();
        encode_vlq(2, &mut ft_raw);
        // Entry 0: DESCR_BLOCK (offset 0)
        encode_vlq(BlockType::Descr.to_u64(), &mut ft_raw);
        ft_raw.extend_from_slice(b"storing\0");
        encode_vlq(ft_payload_off, &mut ft_raw);
        encode_vlq(8, &mut ft_raw);
        encode_vlq(8, &mut ft_raw);
        ft_raw.extend_from_slice(&descr_crc.to_le_bytes());

        // Entry 1: DIR_BLOCK
        encode_vlq(BlockType::Dir.to_u64(), &mut ft_raw);
        ft_raw.extend_from_slice(dir_comp_name.as_bytes());
        ft_raw.push(0);
        encode_vlq(ft_payload_off - dir_block_off, &mut ft_raw);
        encode_vlq(dir_raw.len() as u64, &mut ft_raw);
        encode_vlq(dir_payload.len() as u64, &mut ft_raw);
        ft_raw.extend_from_slice(&dir_crc.to_le_bytes());
        ft_raw.extend_from_slice(&[0u8; 4]);

        let (ft_comp_name, ft_payload) = self.encode_meta(&ft_raw);
        let ft_crc = crc32fast::hash(&ft_payload);
        out.extend_from_slice(&ft_payload);
        write_block_descriptor(
            &mut out,
            BlockType::Footer,
            &ft_comp_name,
            ft_raw.len() as u64,
            ft_payload.len() as u64,
            ft_crc,
        );

        out
    }

    fn encode_meta(&self, raw: &[u8]) -> (String, Vec<u8>) {
        if !self.compress_metadata_lzma {
            return ("storing".to_owned(), raw.to_vec());
        }
        let mut opts = LZMAOptions::with_preset(4);
        opts.dict_size = 1024 * 1024;
        opts.lc = 3;
        opts.lp = 0;
        opts.pb = 2;
        let mut comp = Vec::new();
        {
            let mut writer =
                LZMAWriter::new_no_header(&mut comp, &opts, false).expect("valid LZMA options");
            std::io::Write::write_all(&mut writer, raw).expect("vec write");
            writer.finish().expect("lzma finish");
        }
        ("lzma:mfbt4:d1m".to_owned(), comp)
    }

    fn encode_dir_block(&self, dir_block_off: u64, block_offsets: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_vlq(self.solid_blocks.len() as u64, &mut out);
        for sb in &self.solid_blocks {
            encode_vlq(sb.files.len() as u64, &mut out);
        }
        for sb in &self.solid_blocks {
            out.extend_from_slice(sb.compressor.as_bytes());
            out.push(0);
        }
        for &off in block_offsets {
            encode_vlq(dir_block_off - off, &mut out);
        }
        for sb in &self.solid_blocks {
            encode_vlq(sb.payload.len() as u64, &mut out);
        }

        // Collect unique parent directories.
        let mut dir_map = BTreeMap::<String, usize>::new();
        let mut dirs = Vec::<String>::new();
        dir_map.insert(String::new(), 0);
        dirs.push(String::new());

        let mut flat_files = Vec::new();
        for sb in &self.solid_blocks {
            for f in &sb.files {
                let s = f.path.as_str();
                let (dir_part, base_name) = match s.rsplit_once('/') {
                    Some((d, b)) => (d.to_owned(), b.to_owned()),
                    None => (String::new(), s.to_owned()),
                };
                let dir_id = if let Some(&id) = dir_map.get(&dir_part) {
                    id
                } else {
                    let id = dirs.len();
                    dir_map.insert(dir_part.clone(), id);
                    dirs.push(dir_part);
                    id
                };
                flat_files.push((f, base_name, dir_id));
            }
        }

        encode_vlq(dirs.len() as u64, &mut out);
        for d in &dirs {
            out.extend_from_slice(d.as_bytes());
            out.push(0);
        }
        for (_, name, _) in &flat_files {
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
        for (_, _, dir_id) in &flat_files {
            encode_vlq(*dir_id as u64, &mut out);
        }
        for (f, _, _) in &flat_files {
            encode_vlq(f.orig_size, &mut out);
        }
        for (f, _, _) in &flat_files {
            out.extend_from_slice(&f.mtime.to_le_bytes());
        }
        for (f, _, _) in &flat_files {
            out.push(u8::from(f.is_dir));
        }
        for (f, _, _) in &flat_files {
            out.extend_from_slice(&f.crc32.to_le_bytes());
        }
        out.push(0);
        out
    }
}

fn write_block_descriptor(
    out: &mut Vec<u8>,
    block_type: BlockType,
    compressor: &str,
    orig_size: u64,
    comp_size: u64,
    data_crc: u32,
) {
    let start = out.len();
    out.extend_from_slice(&FREEARC_MAGIC);
    encode_vlq(block_type.to_u64(), out);
    out.extend_from_slice(compressor.as_bytes());
    out.push(0);
    encode_vlq(orig_size, out);
    encode_vlq(comp_size, out);
    out.extend_from_slice(&data_crc.to_le_bytes());
    let hdr_crc = crc32fast::hash(&out[start..]);
    out.extend_from_slice(&hdr_crc.to_le_bytes());
}
