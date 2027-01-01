//! Per-site-pack `ACEP` v1 binary storage, optional `BinaryFuse8` RAM prefilter,
//! and bounded-memory streaming writer.

pub mod acep;
pub mod binary_fuse;

pub use acep::{
    ACEP_FORMAT_VERSION, ACEP_FORMAT_VERSION_STR, ACEP_HEADER_LEN, ACEP_MAGIC, AcepError,
    AcepHeader, AcepLayout, AcepMeta, AcepPack, AcepSummary, AcepWriter, BUCKETED_THRESHOLD,
    DEFAULT_WRITER_MAX_IN_MEMORY_HASHES, PACK_FILE_NAME, hash_host, hash_host_u64,
    write_acep_from_hashes,
};
pub use binary_fuse::BinaryFuse8;
