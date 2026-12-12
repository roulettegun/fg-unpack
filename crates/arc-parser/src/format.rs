#![forbid(unsafe_code)]
//! FreeArc archive binary format parser (`ArC\x01`, footer, directory blocks, solid blocks).

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use lzma_rust2::LZMAReader;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arc_ini::ArcIni;
use crate::method::{parse_method_chain, MethodChain, StageKind};
use crate::security::SafeRelPath;
use crate::vlq::decode_vlq;

/// 4-byte FreeArc archive/block magic (`ArC\x01`).
pub const FREEARC_MAGIC: [u8; 4] = [0x41, 0x72, 0x43, 0x01];

/// Maximum backward scan window from EOF when searching for the archive footer descriptor.
pub const FOOTER_SCAN_WINDOW: usize = 65_536;

/// Hard cap on compressor description strings.
pub const MAX_COMPRESSOR_LEN: usize = 4096;

/// Hard cap on uncompressed metadata (`FOOTER_BLOCK` / `DIR_BLOCK`) to prevent OOM bombs.
pub const MAX_METADATA_ORIG_SIZE: u64 = 64 * 1024 * 1024;

/// Hard cap on blocks listed in a footer.
pub const MAX_BLOCKS: usize = 1_000_000;

/// Hard cap on files listed in a directory block.
pub const MAX_FILES: usize = 10_000_000;

/// Errors returned while parsing FreeArc archives or `arc.ini` configs.
#[derive(Debug, Error)]
pub enum ParseError {
    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(String),
    /// Missing or invalid `ArC\x01` signature or malformed structure.
    #[error("invalid FreeArc format: {0}")]
    InvalidFormat(String),
    /// Unexpected end-of-input while decoding binary fields.
    #[error("unexpected EOF reading {0}")]
    UnexpectedEof(&'static str),
    /// Unsupported metadata compressor (only `storing` and `lzma` are used for headers).
    #[error("unsupported metadata compressor: {0}")]
    UnsupportedMetadataCompressor(String),
    /// Metadata decompression failure.
    #[error("metadata decompression failed: {0}")]
    MetadataDecompress(String),
    /// CRC32 mismatch on descriptor or metadata block.
    #[error("CRC32 mismatch in {context}: expected {expected:#010x}, got {actual:#010x}")]
    CrcMismatch {
        /// Where the mismatch occurred.
        context: &'static str,
        /// Expected CRC32 value.
        expected: u32,
        /// Actual computed CRC32 value.
        actual: u32,
    },
    /// Path-traversal / Zip-Slip or unsafe path rejection.
    #[error("unsafe archive path rejected: {0}")]
    UnsafePath(String),
    /// Invalid method-chain syntax.
    #[error("invalid method chain: {0}")]
    InvalidMethod(String),
    /// Invalid `arc.ini` syntax.
    #[error("invalid arc.ini: {0}")]
    InvalidArcIni(String),
    /// Hard safety limit exceeded (protects against OOM / billion-laughs / zip bombs).
    #[error("safety limit exceeded: {0}")]
    LimitExceeded(String),
}

/// Category of a FitGirl `.bin` archive inferred from its filename.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinCategory {
    /// Mandatory core archive (`fg-01.bin`..`fg-NN.bin`).
    Core,
    /// Selective content/language pack (`fg-selective-*.bin`).
    Selective,
    /// Optional content/bonus pack (`fg-optional-*.bin`).
    Optional,
}

/// Classifies a `.bin` archive filename into [`BinCategory`].
#[must_use]
pub fn classify_bin_filename(file_name: &str) -> BinCategory {
    let lower = file_name.to_ascii_lowercase();
    if lower.starts_with("fg-selective-") || lower.contains("selective") {
        BinCategory::Selective
    } else if lower.starts_with("fg-optional-") || lower.contains("optional") {
        BinCategory::Optional
    } else {
        BinCategory::Core
    }
}

/// FreeArc block type tag encoded in block descriptors and footer entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockType {
    /// Solid compressed data block (`0`).
    Data,
    /// Archive descriptor block (`1`).
    Descr,
    /// Archive header block (`2`).
    Header,
    /// Directory / file table block (`3`).
    Dir,
    /// Trailing footer block (`4`).
    Footer,
    /// Recovery block (`5`).
    Recovery,
    /// Any other non-standard numeric block tag.
    Unknown(u64),
}

impl BlockType {
    /// Converts a raw VLQ block tag into [`BlockType`].
    #[must_use]
    pub fn from_u64(v: u64) -> Self {
        match v {
            0 => Self::Data,
            1 => Self::Descr,
            2 => Self::Header,
            3 => Self::Dir,
            4 => Self::Footer,
            5 => Self::Recovery,
            other => Self::Unknown(other),
        }
    }

    /// Converts [`BlockType`] into its wire VLQ integer.
    #[must_use]
    pub fn to_u64(self) -> u64 {
        match self {
            Self::Data => 0,
            Self::Descr => 1,
            Self::Header => 2,
            Self::Dir => 3,
            Self::Footer => 4,
            Self::Recovery => 5,
            Self::Unknown(v) => v,
        }
    }
}

/// Trailing block descriptor following a FreeArc metadata block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockDescriptor {
    /// Block type tag.
    pub block_type: BlockType,
    /// Compression method string (e.g. `"storing"` or `"lzma:mfbt4:d1m"`).
    pub compressor: String,
    /// Uncompressed payload size in bytes.
    pub orig_size: u64,
    /// Compressed payload size in bytes.
    pub comp_size: u64,
    /// Payload CRC32 stored in the descriptor.
    pub data_crc: u32,
    /// Descriptor/header CRC32 stored at the end of the descriptor.
    pub header_crc: u32,
}

/// Block location entry recorded inside `FOOTER_BLOCK`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterEntry {
    /// Block type tag.
    pub block_type: BlockType,
    /// Compressor string.
    pub compressor: String,
    /// Absolute offset of the block's payload in the archive file.
    pub offset: u64,
    /// Uncompressed payload size.
    pub orig_size: u64,
    /// Compressed payload size.
    pub comp_size: u64,
    /// CRC32 recorded in footer.
    pub crc: u32,
}

/// A solid compressed block containing zero or more files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolidBlock {
    /// Zero-based solid block index.
    pub index: usize,
    /// Raw compressor chain string.
    pub compressor: String,
    /// Parsed method chain.
    pub method: MethodChain,
    /// Absolute file offset of the compressed payload.
    pub offset: u64,
    /// Compressed payload size in bytes.
    pub comp_size: u64,
    /// Total uncompressed bytes of all files in this solid block.
    pub total_orig_size: u64,
    /// Number of directory + file entries associated with this solid block.
    pub entry_count: usize,
}

/// A validated file or directory entry inside an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Validated safe relative output path.
    pub path: SafeRelPath,
    /// Uncompressed file size in bytes (0 for directories).
    pub size: u64,
    /// Unix modification timestamp (seconds).
    pub mtime: u32,
    /// True if this entry represents a directory rather than a regular file.
    pub is_dir: bool,
    /// Uncompressed IEEE CRC32 recorded in the directory block.
    pub crc32: u32,
    /// Index of the owning solid block.
    pub solid_block_index: usize,
    /// Byte offset inside the decompressed stream of `solid_block_index`.
    pub offset_in_block: u64,
}

/// Codec classification summary for `fg-unpack inspect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSummary {
    /// Total archive size in bytes.
    pub archive_size: u64,
    /// Number of solid blocks (excluding empty directory-only `storing` blocks if desired, or all).
    pub solid_block_count: usize,
    /// Total regular file count.
    pub file_count: usize,
    /// Total directory entry count.
    pub dir_count: usize,
    /// Total uncompressed bytes across all regular files.
    pub total_uncompressed_bytes: u64,
    /// Unique native codec names used.
    pub native_codecs: Vec<String>,
    /// Unique external shim codec names used.
    pub shim_codecs: Vec<String>,
}

/// Parsed FreeArc archive metadata (zero-copy over file offsets; payloads stay on disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    /// Total archive byte length.
    pub archive_size: u64,
    /// Archive version / flags bytes following the initial `ArC\x01` header.
    pub header_flags: [u8; 4],
    /// Footer block descriptor.
    pub footer_descriptor: BlockDescriptor,
    /// Blocks indexed by `FOOTER_BLOCK`.
    pub footer_entries: Vec<FooterEntry>,
    /// Solid blocks defined in `DIR_BLOCK`.
    pub solid_blocks: Vec<SolidBlock>,
    /// All validated entries (directories and regular files).
    pub entries: Vec<FileEntry>,
}

impl Archive {
    /// Parses a FreeArc archive from an on-disk path using bounded seeks (O(metadata) RAM).
    pub fn open(path: &Path, arc_ini: Option<&ArcIni>) -> Result<Self, ParseError> {
        let mut file = File::open(path)
            .map_err(|e| ParseError::Io(format!("failed to open {}: {e}", path.display())))?;
        Self::parse_reader(&mut file, arc_ini)
    }

    /// Parses a FreeArc archive from an in-memory byte slice.
    pub fn parse_bytes(data: &[u8], arc_ini: Option<&ArcIni>) -> Result<Self, ParseError> {
        let mut cursor = std::io::Cursor::new(data);
        Self::parse_reader(&mut cursor, arc_ini)
    }

    /// Parses a FreeArc archive from any `Read + Seek` source without loading solid payloads.
    pub fn parse_reader<R: Read + Seek>(
        reader: &mut R,
        arc_ini: Option<&ArcIni>,
    ) -> Result<Self, ParseError> {
        let archive_size = reader
            .seek(SeekFrom::End(0))
            .map_err(|e| ParseError::Io(format!("seek end failed: {e}")))?;
        let header_flags = read_archive_header(reader, archive_size)?;

        let (ft_payload_off, footer_descriptor) = read_footer_descriptor(reader, archive_size)?;
        let ft_comp = read_exact_at(reader, ft_payload_off, footer_descriptor.comp_size as usize)?;
        let ft_raw = decompress_metadata(
            &footer_descriptor.compressor,
            &ft_comp,
            footer_descriptor.orig_size,
        )?;
        let footer_entries = parse_footer_payload(&ft_raw, ft_payload_off, archive_size)?;

        let mut solid_blocks = Vec::new();
        let mut entries = Vec::new();
        for entry in &footer_entries {
            process_footer_entry(
                reader,
                entry,
                ft_payload_off,
                archive_size,
                arc_ini,
                &mut solid_blocks,
                &mut entries,
            )?;
        }

        Ok(Self {
            archive_size,
            header_flags,
            footer_descriptor,
            footer_entries,
            solid_blocks,
            entries,
        })
    }

    /// Computes a codec and file summary for reporting (`fg-unpack inspect`).
    #[must_use]
    pub fn summary(&self) -> ArchiveSummary {
        let mut native = BTreeSet::<String>::new();
        let mut shim = BTreeSet::<String>::new();
        for sb in &self.solid_blocks {
            if sb.entry_count == 0 && sb.comp_size == 0 && sb.compressor == "storing" {
                continue;
            }
            for st in &sb.method.stages {
                match st.kind {
                    StageKind::Native => {
                        native.insert(st.name.clone());
                    }
                    StageKind::ExternalShim => {
                        shim.insert(st.name.clone());
                    }
                }
            }
        }
        let mut file_count = 0usize;
        let mut dir_count = 0usize;
        let mut total_uncompressed_bytes = 0u64;
        for e in &self.entries {
            if e.is_dir {
                dir_count += 1;
            } else {
                file_count += 1;
                total_uncompressed_bytes = total_uncompressed_bytes.saturating_add(e.size);
            }
        }

        ArchiveSummary {
            archive_size: self.archive_size,
            solid_block_count: self.solid_blocks.len(),
            file_count,
            dir_count,
            total_uncompressed_bytes,
            native_codecs: native.into_iter().collect(),
            shim_codecs: shim.into_iter().collect(),
        }
    }
}

fn read_archive_header<R: Read + Seek>(
    reader: &mut R,
    archive_size: u64,
) -> Result<[u8; 4], ParseError> {
    if archive_size < 16 {
        return Err(ParseError::InvalidFormat(
            "file too small to be a FreeArc archive".to_owned(),
        ));
    }
    let mut hdr = [0u8; 8];
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| ParseError::Io(format!("seek header failed: {e}")))?;
    reader
        .read_exact(&mut hdr)
        .map_err(|e| ParseError::Io(format!("read header failed: {e}")))?;
    if hdr[..4] != FREEARC_MAGIC {
        return Err(ParseError::InvalidFormat(
            "missing ArC\\x01 archive header magic".to_owned(),
        ));
    }
    Ok([hdr[4], hdr[5], hdr[6], hdr[7]])
}

fn read_footer_descriptor<R: Read + Seek>(
    reader: &mut R,
    archive_size: u64,
) -> Result<(u64, BlockDescriptor), ParseError> {
    let scan_len = archive_size.min(FOOTER_SCAN_WINDOW as u64) as usize;
    let scan_start = archive_size - scan_len as u64;
    reader
        .seek(SeekFrom::Start(scan_start))
        .map_err(|e| ParseError::Io(format!("seek tail failed: {e}")))?;
    let mut tail = vec![0u8; scan_len];
    reader
        .read_exact(&mut tail)
        .map_err(|e| ParseError::Io(format!("read tail failed: {e}")))?;

    let (ft_desc_rel, footer_descriptor) = locate_footer_descriptor(&tail)?;
    let ft_desc_off = scan_start
        .checked_add(ft_desc_rel as u64)
        .ok_or_else(|| ParseError::LimitExceeded("footer offset overflow".to_owned()))?;
    if footer_descriptor.orig_size > MAX_METADATA_ORIG_SIZE
        || footer_descriptor.comp_size > MAX_METADATA_ORIG_SIZE
    {
        return Err(ParseError::LimitExceeded(format!(
            "footer metadata size ({}/{}) exceeds cap {MAX_METADATA_ORIG_SIZE}",
            footer_descriptor.orig_size, footer_descriptor.comp_size
        )));
    }
    let ft_payload_off = ft_desc_off
        .checked_sub(footer_descriptor.comp_size)
        .ok_or_else(|| {
            ParseError::InvalidFormat("footer comp_size exceeds footer offset".to_owned())
        })?;
    Ok((ft_payload_off, footer_descriptor))
}

fn process_footer_entry<R: Read + Seek>(
    reader: &mut R,
    entry: &FooterEntry,
    ft_payload_off: u64,
    archive_size: u64,
    arc_ini: Option<&ArcIni>,
    solid_blocks: &mut Vec<SolidBlock>,
    entries: &mut Vec<FileEntry>,
) -> Result<(), ParseError> {
    if entry.orig_size > MAX_METADATA_ORIG_SIZE || entry.comp_size > MAX_METADATA_ORIG_SIZE {
        return Err(ParseError::LimitExceeded(format!(
            "metadata block {:?} size exceeds cap",
            entry.block_type
        )));
    }
    if entry.block_type == BlockType::Descr {
        if let Some(desc_off) = entry.offset.checked_add(entry.comp_size) {
            if desc_off + 24 <= archive_size {
                let buf =
                    read_exact_at(reader, desc_off, (archive_size - desc_off).min(4200) as usize)?;
                if let Ok((desc, _)) = parse_block_descriptor(&buf) {
                    if desc.data_crc != entry.crc {
                        return Err(ParseError::CrcMismatch {
                            context: "DESCR_BLOCK",
                            expected: entry.crc,
                            actual: desc.data_crc,
                        });
                    }
                }
            }
        }
    } else if entry.block_type == BlockType::Dir {
        if let Some(desc_off) = entry.offset.checked_add(entry.comp_size) {
            if desc_off < ft_payload_off {
                let max_probe = (ft_payload_off - desc_off).min(4200) as usize;
                let desc_buf = read_exact_at(reader, desc_off, max_probe)?;
                if desc_buf.starts_with(&FREEARC_MAGIC) {
                    let (desc, _) = parse_block_descriptor(&desc_buf)?;
                    if desc.data_crc != entry.crc {
                        return Err(ParseError::CrcMismatch {
                            context: "DIR_BLOCK",
                            expected: entry.crc,
                            actual: desc.data_crc,
                        });
                    }
                }
            }
        }
        let dir_comp = read_exact_at(reader, entry.offset, entry.comp_size as usize)?;
        let dir_raw = decompress_metadata(&entry.compressor, &dir_comp, entry.orig_size)?;
        parse_dir_block(
            &dir_raw,
            entry.offset,
            archive_size,
            arc_ini,
            solid_blocks,
            entries,
        )?;
    }
    Ok(())
}

fn read_exact_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, ParseError> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| ParseError::Io(format!("seek to {offset} failed: {e}")))?;
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|_| ParseError::UnexpectedEof("block payload"))?;
    Ok(buf)
}

fn locate_footer_descriptor(tail: &[u8]) -> Result<(usize, BlockDescriptor), ParseError> {
    let mut search_end = tail.len();
    while let Some(pos) = rfind_magic(&tail[..search_end]) {
        if let Ok((desc, used)) = parse_block_descriptor(&tail[pos..]) {
            if desc.block_type == BlockType::Footer && pos + used <= tail.len() {
                return Ok((pos, desc));
            }
        }
        if pos == 0 {
            break;
        }
        search_end = pos;
    }
    Err(ParseError::InvalidFormat(
        "could not locate valid FreeArc FOOTER_BLOCK descriptor".to_owned(),
    ))
}

fn rfind_magic(haystack: &[u8]) -> Option<usize> {
    if haystack.len() < 4 {
        return None;
    }
    (0..=haystack.len() - 4)
        .rev()
        .find(|&i| haystack[i..i + 4] == FREEARC_MAGIC)
}

/// Parses a FreeArc trailing `BlockDescriptor` starting with `ArC\x01`.
pub fn parse_block_descriptor(buf: &[u8]) -> Result<(BlockDescriptor, usize), ParseError> {
    if buf.len() < 4 {
        return Err(ParseError::UnexpectedEof("block descriptor magic"));
    }
    if buf[..4] != FREEARC_MAGIC {
        return Err(ParseError::InvalidFormat(
            "missing ArC\\x01 block descriptor magic".to_owned(),
        ));
    }

    let mut pos = 4usize;
    let (btype_raw, n) = decode_vlq(&buf[pos..])?;
    pos += n;
    let block_type = BlockType::from_u64(btype_raw);

    let (compressor, n) = read_cstr(&buf[pos..], MAX_COMPRESSOR_LEN)?;
    pos += n;

    let (orig_size, n) = decode_vlq(&buf[pos..])?;
    pos += n;

    let (comp_size, n) = decode_vlq(&buf[pos..])?;
    pos += n;

    if buf.len() < pos + 8 {
        return Err(ParseError::UnexpectedEof("block descriptor CRC fields"));
    }
    let data_crc = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
    pos += 4;
    let header_crc = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
    pos += 4;

    Ok((
        BlockDescriptor {
            block_type,
            compressor,
            orig_size,
            comp_size,
            data_crc,
            header_crc,
        },
        pos,
    ))
}

fn read_cstr(buf: &[u8], max_len: usize) -> Result<(String, usize), ParseError> {
    let limit = buf.len().min(max_len + 1);
    let Some(nul_pos) = buf[..limit].iter().position(|&b| b == 0) else {
        if buf.len() > max_len {
            return Err(ParseError::LimitExceeded(format!(
                "C-string exceeds max length {max_len}"
            )));
        }
        return Err(ParseError::UnexpectedEof("NUL-terminated string"));
    };
    let s = std::str::from_utf8(&buf[..nul_pos])
        .map_err(|_| ParseError::InvalidFormat("non-UTF8 metadata string".to_owned()))?
        .to_owned();
    Ok((s, nul_pos + 1))
}

fn read_u32_le(buf: &[u8], pos: &mut usize) -> Result<u32, ParseError> {
    let end = pos
        .checked_add(4)
        .ok_or(ParseError::UnexpectedEof("u32 overflow"))?;
    if buf.len() < end {
        return Err(ParseError::UnexpectedEof("u32 field"));
    }
    let val = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos = end;
    Ok(val)
}

/// Decompresses a metadata block payload (`storing` or raw-LZMA1 `lzma[:params]`).
pub fn decompress_metadata(
    compressor: &str,
    compressed: &[u8],
    orig_size: u64,
) -> Result<Vec<u8>, ParseError> {
    if orig_size > MAX_METADATA_ORIG_SIZE {
        return Err(ParseError::LimitExceeded(format!(
            "metadata orig_size {orig_size} exceeds cap {MAX_METADATA_ORIG_SIZE}"
        )));
    }
    let target_len = usize::try_from(orig_size)
        .map_err(|_| ParseError::LimitExceeded("metadata orig_size overflows usize".to_owned()))?;

    let head = compressor
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match head.as_str() {
        "storing" | "store" => {
            if compressed.len() != target_len {
                return Err(ParseError::InvalidFormat(format!(
                    "storing metadata size mismatch: comp {} != orig {}",
                    compressed.len(),
                    target_len
                )));
            }
            Ok(compressed.to_vec())
        }
        "lzma" => {
            let (lc, lp, pb, dict_size) = parse_lzma_params(compressor)?;
            let mut reader = LZMAReader::new(compressed, orig_size, lc, lp, pb, dict_size, None)
                .map_err(|e| ParseError::MetadataDecompress(e.to_string()))?;
            let mut out = Vec::with_capacity(target_len.min(1024 * 1024));
            let mut limited = (&mut reader).take(orig_size.saturating_add(1));
            limited
                .read_to_end(&mut out)
                .map_err(|e| ParseError::MetadataDecompress(e.to_string()))?;
            if out.len() != target_len {
                return Err(ParseError::MetadataDecompress(format!(
                    "decompressed metadata size {} != expected {}",
                    out.len(),
                    target_len
                )));
            }
            Ok(out)
        }
        other => Err(ParseError::UnsupportedMetadataCompressor(other.to_owned())),
    }
}

/// Parses FreeArc LZMA parameters like `lzma:mfbt4:d1m:lc3:lp0:pb2`.
pub fn parse_lzma_params(compressor: &str) -> Result<(u32, u32, u32, u32), ParseError> {
    let mut lc = 3u32;
    let mut lp = 0u32;
    let mut pb = 2u32;
    let mut dict_size = 8 * 1024 * 1024u32;

    for seg in compressor.split(':').skip(1) {
        let lower = seg.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("lc") {
            if let Ok(v) = rest.parse::<u32>() {
                if v <= 8 {
                    lc = v;
                }
            }
        } else if let Some(rest) = lower.strip_prefix("lp") {
            if let Ok(v) = rest.parse::<u32>() {
                if v <= 4 {
                    lp = v;
                }
            }
        } else if let Some(rest) = lower.strip_prefix("pb") {
            if let Ok(v) = rest.parse::<u32>() {
                if v <= 4 {
                    pb = v;
                }
            }
        } else if let Some(rest) = lower.strip_prefix('d') {
            if let Some(sz) = parse_size_suffix(rest) {
                if sz == 0 || sz > 256 * 1024 * 1024 {
                    return Err(ParseError::LimitExceeded(format!(
                        "LZMA metadata dict size {sz} out of bounds"
                    )));
                }
                dict_size = sz;
            }
        }
    }

    Ok((lc, lp, pb, dict_size))
}

fn parse_size_suffix(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let (num_str, mult) = if let Some(r) = s.strip_suffix('k') {
        (r, 1024u64)
    } else if let Some(r) = s.strip_suffix('m') {
        (r, 1024u64 * 1024)
    } else if let Some(r) = s.strip_suffix('g') {
        (r, 1024u64 * 1024 * 1024)
    } else {
        (s, 1u64)
    };
    let n: u64 = num_str.parse().ok()?;
    let total = n.checked_mul(mult)?;
    u32::try_from(total).ok()
}

fn parse_footer_payload(
    raw: &[u8],
    ft_payload_off: u64,
    archive_size: u64,
) -> Result<Vec<FooterEntry>, ParseError> {
    let mut pos = 0usize;
    let (num_blocks_u64, n) = decode_vlq(&raw[pos..])?;
    pos += n;
    let num_blocks = usize::try_from(num_blocks_u64)
        .map_err(|_| ParseError::LimitExceeded("footer block count overflows usize".to_owned()))?;
    if num_blocks > MAX_BLOCKS {
        return Err(ParseError::LimitExceeded(format!(
            "footer block count {num_blocks} exceeds cap {MAX_BLOCKS}"
        )));
    }

    let mut entries = Vec::with_capacity(num_blocks);
    for _ in 0..num_blocks {
        let (bt_raw, n) = decode_vlq(&raw[pos..])?;
        pos += n;
        let (comp, n) = read_cstr(&raw[pos..], MAX_COMPRESSOR_LEN)?;
        pos += n;
        let (rel_pos, n) = decode_vlq(&raw[pos..])?;
        pos += n;
        let (orig_size, n) = decode_vlq(&raw[pos..])?;
        pos += n;
        let (comp_size, n) = decode_vlq(&raw[pos..])?;
        pos += n;
        let crc = read_u32_le(raw, &mut pos)?;

        let offset = ft_payload_off.checked_sub(rel_pos).ok_or_else(|| {
            ParseError::InvalidFormat("footer block relative offset underflow".to_owned())
        })?;
        let end = offset.checked_add(comp_size).ok_or_else(|| {
            ParseError::LimitExceeded("footer block end offset overflow".to_owned())
        })?;
        if end > archive_size {
            return Err(ParseError::InvalidFormat(format!(
                "footer block extends past archive EOF ({end} > {archive_size})"
            )));
        }

        entries.push(FooterEntry {
            block_type: BlockType::from_u64(bt_raw),
            compressor: comp,
            offset,
            orig_size,
            comp_size,
            crc,
        });
    }

    Ok(entries)
}

fn parse_dir_block(
    raw: &[u8],
    dir_block_off: u64,
    archive_size: u64,
    arc_ini: Option<&ArcIni>,
    solid_blocks: &mut Vec<SolidBlock>,
    entries: &mut Vec<FileEntry>,
) -> Result<(), ParseError> {
    let mut pos = 0usize;
    let nsolid = read_capped_count(raw, &mut pos, MAX_BLOCKS, "solid block count")?;
    let (block_file_counts, total_entries) = read_block_file_counts(raw, &mut pos, nsolid)?;
    let compressors = read_cstr_vec(raw, &mut pos, nsolid)?;
    let block_rels = read_vlq_vec(raw, &mut pos, nsolid)?;
    let block_csizes = read_vlq_vec(raw, &mut pos, nsolid)?;

    let ndirs = read_capped_count(raw, &mut pos, MAX_FILES, "dir count")?;
    let dirs = read_cstr_vec(raw, &mut pos, ndirs)?;
    let names = read_cstr_vec(raw, &mut pos, total_entries)?;
    let dir_ids = read_vlq_vec(raw, &mut pos, total_entries)?;
    let sizes = read_vlq_vec(raw, &mut pos, total_entries)?;

    let mut mtimes = Vec::with_capacity(total_entries);
    for _ in 0..total_entries {
        mtimes.push(read_u32_le(raw, &mut pos)?);
    }

    if raw.len()
        < pos
            .checked_add(total_entries)
            .ok_or(ParseError::UnexpectedEof("is_dir flags"))?
    {
        return Err(ParseError::UnexpectedEof("is_dir flags"));
    }
    let is_dirs = &raw[pos..pos + total_entries];
    pos += total_entries;

    let mut crcs = Vec::with_capacity(total_entries);
    for _ in 0..total_entries {
        crcs.push(read_u32_le(raw, &mut pos)?);
    }

    let base_solid_idx = solid_blocks.len();
    for i in 0..nsolid {
        let offset = dir_block_off.checked_sub(block_rels[i]).ok_or_else(|| {
            ParseError::InvalidFormat("solid block relative offset underflow".to_owned())
        })?;
        let end = offset
            .checked_add(block_csizes[i])
            .ok_or_else(|| ParseError::LimitExceeded("solid block end overflow".to_owned()))?;
        if end > archive_size || end > dir_block_off {
            return Err(ParseError::InvalidFormat(format!(
                "solid block {i} payload [{offset}..{end}] overlaps directory/EOF"
            )));
        }
        solid_blocks.push(SolidBlock {
            index: base_solid_idx + i,
            compressor: compressors[i].clone(),
            method: parse_method_chain(&compressors[i], arc_ini)?,
            offset,
            comp_size: block_csizes[i],
            total_orig_size: 0,
            entry_count: block_file_counts[i],
        });
    }

    let mut entry_cursor = 0usize;
    for (local_blk, &count) in block_file_counts.iter().enumerate() {
        let sb_idx = base_solid_idx + local_blk;
        let mut offset_in_block = 0u64;
        for _ in 0..count {
            let i = entry_cursor;
            entry_cursor += 1;
            let did = usize::try_from(dir_ids[i])
                .map_err(|_| ParseError::InvalidFormat("dir index overflow".to_owned()))?;
            let dir_str = dirs.get(did).ok_or_else(|| {
                ParseError::InvalidFormat(format!("dir index {did} out of bounds"))
            })?;
            let is_dir_flag = is_dirs[i];
            if is_dir_flag > 1 {
                return Err(ParseError::UnsafePath(format!(
                    "unsafe entry attribute/symlink flag {is_dir_flag:#x} on {:?}",
                    names[i]
                )));
            }
            let is_dir = is_dir_flag == 1;
            let safe_path = SafeRelPath::from_dir_and_name(dir_str, &names[i])?;
            let size = if is_dir { 0 } else { sizes[i] };
            let next_offset = offset_in_block.checked_add(size).ok_or_else(|| {
                ParseError::LimitExceeded("solid block uncompressed size overflow".to_owned())
            })?;
            entries.push(FileEntry {
                path: safe_path,
                size,
                mtime: mtimes[i],
                is_dir,
                crc32: crcs[i],
                solid_block_index: sb_idx,
                offset_in_block,
            });
            offset_in_block = next_offset;
        }
        solid_blocks[sb_idx].total_orig_size = offset_in_block;
    }

    Ok(())
}

fn read_capped_count(
    raw: &[u8],
    pos: &mut usize,
    cap: usize,
    label: &str,
) -> Result<usize, ParseError> {
    let (v, n) = decode_vlq(&raw[*pos..])?;
    *pos += n;
    let count =
        usize::try_from(v).map_err(|_| ParseError::LimitExceeded(format!("{label} overflows")))?;
    if count > cap {
        return Err(ParseError::LimitExceeded(format!(
            "{label} {count} exceeds cap {cap}"
        )));
    }
    Ok(count)
}

fn read_block_file_counts(
    raw: &[u8],
    pos: &mut usize,
    nsolid: usize,
) -> Result<(Vec<usize>, usize), ParseError> {
    let mut counts = Vec::with_capacity(nsolid);
    let mut total = 0usize;
    for _ in 0..nsolid {
        let cnt = read_capped_count(raw, pos, MAX_FILES, "block file count")?;
        total = total
            .checked_add(cnt)
            .ok_or_else(|| ParseError::LimitExceeded("total file count overflow".to_owned()))?;
        if total > MAX_FILES {
            return Err(ParseError::LimitExceeded(format!(
                "total file count {total} exceeds cap {MAX_FILES}"
            )));
        }
        counts.push(cnt);
    }
    Ok((counts, total))
}

fn read_cstr_vec(raw: &[u8], pos: &mut usize, count: usize) -> Result<Vec<String>, ParseError> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let (s, n) = read_cstr(&raw[*pos..], MAX_COMPRESSOR_LEN)?;
        *pos += n;
        out.push(s);
    }
    Ok(out)
}

fn read_vlq_vec(raw: &[u8], pos: &mut usize, count: usize) -> Result<Vec<u64>, ParseError> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let (v, n) = decode_vlq(&raw[*pos..])?;
        *pos += n;
        out.push(v);
    }
    Ok(out)
}
