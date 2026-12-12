#![forbid(unsafe_code)]
//! Zero-copy parser for FreeArc (`.arc` / `.bin`) archives and `arc.ini` configurations.

pub mod arc_ini;
pub mod builder;
pub mod format;
pub mod method;
pub mod security;
pub mod vlq;

pub use arc_ini::{ArcIni, ExternalCompressor, IoMode};
pub use builder::{ArchiveBuilder, BuilderFile, SolidBlockSpec};
pub use format::{
    classify_bin_filename, Archive, ArchiveSummary, BinCategory, BlockDescriptor, BlockType,
    FileEntry, FooterEntry, ParseError, SolidBlock, FREEARC_MAGIC, MAX_METADATA_ORIG_SIZE,
};
pub use method::{parse_method_chain, MethodChain, StageKind, StageSpec, WrapperSpec};
pub use security::SafeRelPath;
pub use vlq::{decode_vlq, encode_vlq};
