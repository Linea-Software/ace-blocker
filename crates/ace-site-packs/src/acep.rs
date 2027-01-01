//! `ACEP` v1 binary site-pack reader and streaming writer.
//!
//! See `docs/SITE_PACK_FORMAT.md` for the byte-level specification.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ace_core::{BlockingResult, UriHash};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::binary_fuse::BinaryFuse8;

/// Canonical filename for a site pack binary inside its pack directory and release ZIP.
pub const PACK_FILE_NAME: &str = "pack.acep";

/// 4-byte ASCII magic header (`ACEP`).
pub const ACEP_MAGIC: [u8; 4] = *b"ACEP";

/// Current binary format version. Fixes XXH3-64 unsigned hashing, Little-Endian
/// encoding, and SHA-256 payload integrity.
pub const ACEP_FORMAT_VERSION: u16 = 1;

/// String representation for manifests and metadata schemas.
pub const ACEP_FORMAT_VERSION_STR: &str = "1";

/// Fixed binary header size in bytes.
pub const ACEP_HEADER_LEN: usize = 64;

/// Maximum metadata JSON payload size (16 KiB).
pub const MAX_META_LEN: usize = 16 * 1024;

/// Maximum supported `.acep` file size (2 GiB).
pub const MAX_PACK_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Entry count threshold at which [`AcepLayout::Bucketed16x48`] is used instead
/// of [`AcepLayout::Flat64`].
pub const BUCKETED_THRESHOLD: u64 = 32_768;

/// Number of 16-bit prefix buckets (`2^16`).
pub const BUCKET_COUNT: usize = 65_536;

/// Number of `u32` prefix-sum entries in the bucket offset table (`2^16 + 1`).
pub const BUCKET_OFFSETS_LEN: usize = BUCKET_COUNT + 1;

/// Byte size of the bucket offset table (`65_537 * 4 = 262_148` bytes).
pub const BUCKET_OFFSETS_BYTES: usize = BUCKET_OFFSETS_LEN * 4;

/// Default in-memory hash budget before [`AcepWriter`] spills sorted runs to
/// disk (~32 MiB of `u64`s, covering all standard packs in a single RAM pass).
pub const DEFAULT_WRITER_MAX_IN_MEMORY_HASHES: usize = 4_000_000;

/// Errors produced when reading, validating, or writing an `.acep` file.
#[derive(Debug, Error)]
pub enum AcepError {
    #[error("I/O error on site pack file: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid ACEP magic header")]
    InvalidMagic,
    #[error("unsupported ACEP format version: {0}")]
    UnsupportedVersion(u16),
    #[error("unsupported ACEP layout id: {0}")]
    UnsupportedLayout(u8),
    #[error("ACEP Flat64 layout exceeds maximum entry threshold ({0} >= {BUCKETED_THRESHOLD})")]
    FlatLayoutExceedsThreshold(u64),
    #[error("unsupported ACEP header flags: {0:#x}")]
    UnsupportedFlags(u8),
    #[error("non-zero reserved header field: {0:#x}")]
    NonZeroReserved(u32),
    #[error("ACEP metadata exceeds {MAX_META_LEN} bytes ({0} bytes)")]
    MetadataTooLarge(u32),
    #[error("invalid ACEP metadata JSON: {0}")]
    InvalidMetadata(String),
    #[error("non-zero padding byte after ACEP metadata")]
    NonZeroPadding,
    #[error("ACEP file exceeds maximum size limit ({0} bytes)")]
    FileTooLarge(u64),
    #[error("ACEP file size mismatch: expected {expected} bytes, found {actual}")]
    FileSizeMismatch { expected: u64, actual: u64 },
    #[error("ACEP payload SHA-256 mismatch")]
    ChecksumMismatch,
    #[error("invalid ACEP bucket offset table: {0}")]
    InvalidBucketOffsets(String),
    #[error("ACEP payload hashes are not strictly sorted/unique")]
    UnsortedOrDuplicateHashes,
    #[error("ACEP write cancelled")]
    Cancelled,
}

/// Payload storage layout inside an `.acep` v1 file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AcepLayout {
    /// Sorted `[u64; entry_count]` in Little-Endian (used below [`BUCKETED_THRESHOLD`]).
    Flat64 = 0,
    /// `[u32; 65_537]` prefix-sum bucket offsets + `[[u8; 6]; entry_count]` low-48-bit suffixes.
    Bucketed16x48 = 1,
}

impl AcepLayout {
    fn from_byte(value: u8) -> Result<Self, AcepError> {
        match value {
            0 => Ok(Self::Flat64),
            1 => Ok(Self::Bucketed16x48),
            other => Err(AcepError::UnsupportedLayout(other)),
        }
    }

    /// Computes the exact payload byte length for `entry_count`, checking overflow
    /// and the [`MAX_PACK_FILE_BYTES`] cap.
    fn expected_payload_len(self, entry_count: u64) -> Result<u64, AcepError> {
        let len = match self {
            Self::Flat64 => {
                if entry_count >= BUCKETED_THRESHOLD {
                    return Err(AcepError::FlatLayoutExceedsThreshold(entry_count));
                }
                entry_count
                    .checked_mul(8)
                    .ok_or(AcepError::FileTooLarge(u64::MAX))?
            }
            Self::Bucketed16x48 => {
                if entry_count > u64::from(u32::MAX) {
                    return Err(AcepError::FileTooLarge(u64::MAX));
                }
                entry_count
                    .checked_mul(6)
                    .and_then(|bytes| bytes.checked_add(BUCKET_OFFSETS_BYTES as u64))
                    .ok_or(AcepError::FileTooLarge(u64::MAX))?
            }
        };
        if len > MAX_PACK_FILE_BYTES {
            return Err(AcepError::FileTooLarge(len));
        }
        Ok(len)
    }
}

/// Optional UTF-8 JSON metadata embedded right after the 64-byte header.
///
/// Field order (`id`, `name`) is alphabetically sorted so `serde_json::to_vec`
/// matches Python's `json.dumps(..., sort_keys=True, separators=(",", ":"), ensure_ascii=False)`
/// byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcepMeta {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Parsed 64-byte fixed header of an `.acep` v1 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcepHeader {
    pub version: u16,
    pub layout: AcepLayout,
    pub flags: u8,
    pub entry_count: u64,
    pub built_at_unix: i64,
    pub meta_len: u32,
    pub payload_sha256: [u8; 32],
}

impl AcepHeader {
    /// Byte offset where the payload begins (always 8-byte aligned).
    pub fn payload_offset(&self) -> u64 {
        let unaligned = ACEP_HEADER_LEN as u64 + u64::from(self.meta_len);
        align8(unaligned)
    }

    /// Number of zero-padding bytes between metadata and payload (`0..=7`).
    pub fn padding_len(&self) -> usize {
        (self.payload_offset() - (ACEP_HEADER_LEN as u64 + u64::from(self.meta_len))) as usize
    }

    /// Exact expected total file length in bytes.
    pub fn expected_file_len(&self) -> Result<u64, AcepError> {
        let payload_len = self.layout.expected_payload_len(self.entry_count)?;
        let total = self
            .payload_offset()
            .checked_add(payload_len)
            .ok_or(AcepError::FileTooLarge(u64::MAX))?;
        if total > MAX_PACK_FILE_BYTES {
            return Err(AcepError::FileTooLarge(total));
        }
        Ok(total)
    }

    pub fn encode(&self) -> [u8; ACEP_HEADER_LEN] {
        let mut buf = [0u8; ACEP_HEADER_LEN];
        buf[0..4].copy_from_slice(&ACEP_MAGIC);
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6] = self.layout as u8;
        buf[7] = self.flags;
        buf[8..16].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.built_at_unix.to_le_bytes());
        buf[24..28].copy_from_slice(&self.meta_len.to_le_bytes());
        // [28..32] reserved = 0
        buf[32..64].copy_from_slice(&self.payload_sha256);
        buf
    }

    pub fn decode(bytes: &[u8; ACEP_HEADER_LEN]) -> Result<Self, AcepError> {
        if bytes[0..4] != ACEP_MAGIC {
            return Err(AcepError::InvalidMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != ACEP_FORMAT_VERSION {
            return Err(AcepError::UnsupportedVersion(version));
        }
        let layout = AcepLayout::from_byte(bytes[6])?;
        let flags = bytes[7];
        if flags != 0 {
            return Err(AcepError::UnsupportedFlags(flags));
        }
        let entry_count = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let built_at_unix = i64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let meta_len = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        if meta_len as usize > MAX_META_LEN {
            return Err(AcepError::MetadataTooLarge(meta_len));
        }
        let reserved = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        if reserved != 0 {
            return Err(AcepError::NonZeroReserved(reserved));
        }
        let mut payload_sha256 = [0u8; 32];
        payload_sha256.copy_from_slice(&bytes[32..64]);

        Ok(Self {
            version,
            layout,
            flags,
            entry_count,
            built_at_unix,
            meta_len,
            payload_sha256,
        })
    }
}

/// XXH3-64 unsigned hash of a normalized host name (ACEP v1 hash function).
#[inline]
pub fn hash_host(host: &str) -> UriHash {
    UriHash::from_text(host)
}

/// XXH3-64 unsigned `u64` hash of a host name.
#[inline]
pub fn hash_host_u64(host: &str) -> u64 {
    UriHash::from_text(host).into_inner()
}

/// Lightweight metadata-only summary returned by [`AcepPack::inspect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcepSummary {
    pub header: AcepHeader,
    pub meta: Option<AcepMeta>,
}

enum AcepBackend {
    /// Small packs (`Flat64`): fully in RAM; file handle closed immediately on open.
    FlatInMemory(Box<[u64]>),
    /// Large packs (`Bucketed16x48`): 256 KiB bucket offsets + optional
    /// `BinaryFuse8` in RAM, backed by stateless positional file reads.
    BucketedDisk {
        file: File,
        suffixes_offset: u64,
        offsets: Box<[u32]>,
        prefilter: Option<BinaryFuse8>,
    },
}

impl std::fmt::Debug for AcepBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FlatInMemory(hashes) => formatter
                .debug_struct("FlatInMemory")
                .field("len", &hashes.len())
                .finish(),
            Self::BucketedDisk {
                suffixes_offset,
                prefilter,
                ..
            } => formatter
                .debug_struct("BucketedDisk")
                .field("suffixes_offset", suffixes_offset)
                .field("has_prefilter", &prefilter.is_some())
                .finish_non_exhaustive(),
        }
    }
}

/// Read-only, lock-free `ACEP` v1 site pack handle.
#[derive(Debug)]
pub struct AcepPack {
    header: AcepHeader,
    meta: Option<AcepMeta>,
    backend: AcepBackend,
}

impl AcepPack {
    /// Reads and validates the header, exact file size, metadata JSON, and padding
    /// without loading the payload or keeping the file open.
    pub fn inspect(path: &Path) -> Result<AcepSummary, AcepError> {
        let mut file = File::open(path)?;
        let (header, meta) = read_and_validate_preamble(&mut file)?;
        Ok(AcepSummary { header, meta })
    }

    /// Fully verifies an `.acep` file: header, size, metadata, padding,
    /// `payload_sha256`, bucket offset monotonicity, and strict hash ordering.
    ///
    /// Used in staging, archive restore, and offline bundle validation.
    pub fn verify(path: &Path) -> Result<AcepSummary, AcepError> {
        let mut file = File::open(path)?;
        let (header, meta) = read_and_validate_preamble(&mut file)?;

        // Rewind to byte 64 and stream-verify SHA-256 + structural ordering.
        file.seek(SeekFrom::Start(ACEP_HEADER_LEN as u64))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut hasher = Sha256::new();

        // Hash metadata + padding.
        let prefix_len = (header.payload_offset() - ACEP_HEADER_LEN as u64) as usize;
        let mut prefix_buf = vec![0u8; prefix_len];
        reader.read_exact(&mut prefix_buf)?;
        hasher.update(&prefix_buf);

        match header.layout {
            AcepLayout::Flat64 => {
                let mut prev: Option<u64> = None;
                let mut buf = [0u8; 8];
                for _ in 0..header.entry_count {
                    reader.read_exact(&mut buf)?;
                    hasher.update(buf);
                    let value = u64::from_le_bytes(buf);
                    if let Some(previous) = prev
                        && value <= previous
                    {
                        return Err(AcepError::UnsortedOrDuplicateHashes);
                    }
                    prev = Some(value);
                }
            }
            AcepLayout::Bucketed16x48 => {
                let mut raw_offsets = vec![0u8; BUCKET_OFFSETS_BYTES];
                reader.read_exact(&mut raw_offsets)?;
                hasher.update(&raw_offsets);
                let offsets = parse_and_validate_offsets(&raw_offsets, header.entry_count)?;

                let mut suffix_buf = [0u8; 6];
                for bucket in 0..BUCKET_COUNT {
                    let count = offsets[bucket + 1] - offsets[bucket];
                    let mut prev: Option<u64> = None;
                    for _ in 0..count {
                        reader.read_exact(&mut suffix_buf)?;
                        hasher.update(suffix_buf);
                        let suffix = decode_u48_le(suffix_buf);
                        if let Some(previous) = prev
                            && suffix <= previous
                        {
                            return Err(AcepError::UnsortedOrDuplicateHashes);
                        }
                        prev = Some(suffix);
                    }
                }
            }
        }

        let actual_sha: [u8; 32] = hasher.finalize().into();
        if actual_sha != header.payload_sha256 {
            return Err(AcepError::ChecksumMismatch);
        }

        Ok(AcepSummary { header, meta })
    }

    /// Opens an `.acep` file for live read-only lookups.
    ///
    /// - `Flat64` packs are loaded fully into RAM (file handle closed).
    /// - `Bucketed16x48` packs load the 256 KiB bucket table into RAM and
    ///   (when `build_prefilter` is `true`) build an in-memory [`BinaryFuse8`]
    ///   so ~99.6% of non-blocked queries complete without any disk I/O.
    pub fn open(path: &Path, build_prefilter: bool) -> Result<Self, AcepError> {
        let mut file = File::open(path)?;
        let (header, meta) = read_and_validate_preamble(&mut file)?;
        let payload_offset = header.payload_offset();

        let backend = match header.layout {
            AcepLayout::Flat64 => {
                file.seek(SeekFrom::Start(payload_offset))?;
                let count = header.entry_count as usize;
                let mut raw = vec![0u8; count * 8];
                file.read_exact(&mut raw)?;
                let mut hashes = Vec::with_capacity(count);
                let mut prev: Option<u64> = None;
                for &chunk in raw.as_chunks::<8>().0 {
                    let value = u64::from_le_bytes(chunk);
                    if let Some(previous) = prev
                        && value <= previous
                    {
                        return Err(AcepError::UnsortedOrDuplicateHashes);
                    }
                    prev = Some(value);
                    hashes.push(value);
                }
                AcepBackend::FlatInMemory(hashes.into_boxed_slice())
            }
            AcepLayout::Bucketed16x48 => {
                file.seek(SeekFrom::Start(payload_offset))?;
                let mut raw_offsets = vec![0u8; BUCKET_OFFSETS_BYTES];
                file.read_exact(&mut raw_offsets)?;
                let offsets = parse_and_validate_offsets(&raw_offsets, header.entry_count)?;
                let suffixes_offset = payload_offset + BUCKET_OFFSETS_BYTES as u64;

                let prefilter = if build_prefilter && header.entry_count > 0 {
                    let keys = read_all_bucketed_keys(&mut file, suffixes_offset, &offsets)?;
                    BinaryFuse8::try_from_unique_keys(&keys)
                } else {
                    None
                };

                AcepBackend::BucketedDisk {
                    file,
                    suffixes_offset,
                    offsets,
                    prefilter,
                }
            }
        };

        Ok(Self {
            header,
            meta,
            backend,
        })
    }

    pub fn header(&self) -> &AcepHeader {
        &self.header
    }

    pub fn meta(&self) -> Option<&AcepMeta> {
        self.meta.as_ref()
    }

    pub fn entry_count(&self) -> u64 {
        self.header.entry_count
    }

    pub fn has_prefilter(&self) -> bool {
        matches!(
            &self.backend,
            AcepBackend::BucketedDisk {
                prefilter: Some(_),
                ..
            }
        )
    }

    /// Returns an instant in-memory decision when possible without disk I/O:
    /// - `Flat64` packs always return `Some(Blocked | NotBlocked)`.
    /// - `Bucketed16x48` packs with a `BinaryFuse8` prefilter return
    ///   `Some(NotBlocked)` for ~99.6% of absent hosts, and `None` when disk
    ///   verification is required.
    #[inline]
    pub fn peek_blocking_result(&self, uri_hash: &UriHash) -> Option<BlockingResult> {
        let hash = uri_hash.into_inner();
        match &self.backend {
            AcepBackend::FlatInMemory(hashes) => Some(if hashes.binary_search(&hash).is_ok() {
                BlockingResult::Blocked
            } else {
                BlockingResult::NotBlocked
            }),
            AcepBackend::BucketedDisk {
                offsets,
                prefilter,
                ..
            } => {
                let bucket = (hash >> 48) as usize;
                if offsets[bucket] == offsets[bucket + 1] {
                    return Some(BlockingResult::NotBlocked);
                }
                if let Some(fuse) = prefilter
                    && !fuse.contains(hash)
                {
                    return Some(BlockingResult::NotBlocked);
                }
                None
            }
        }
    }

    /// Exact membership check for `uri_hash`.
    ///
    /// Completely lock-free: concurrent callers share the read-only file handle
    /// via stateless positional reads (`read_at` / `seek_read`).
    pub fn blocking_result(&self, uri_hash: &UriHash) -> Result<BlockingResult, AcepError> {
        if let Some(fast) = self.peek_blocking_result(uri_hash) {
            return Ok(fast);
        }

        let hash = uri_hash.into_inner();
        let AcepBackend::BucketedDisk {
            file,
            suffixes_offset,
            offsets,
            ..
        } = &self.backend
        else {
            unreachable!("FlatInMemory always resolves in peek_blocking_result");
        };

        let bucket = (hash >> 48) as usize;
        let start = offsets[bucket] as usize;
        let end = offsets[bucket + 1] as usize;
        let count = end - start;
        if count == 0 {
            return Ok(BlockingResult::NotBlocked);
        }

        let target_suffix = hash & 0x0000_FFFF_FFFF_FFFF;
        let byte_offset = suffixes_offset + (start as u64) * 6;
        let byte_len = count * 6;

        // Small stack buffer handles almost all buckets (avg ~40 entries = 240 B
        // on 2.64M packs) with zero heap allocations.
        let mut stack_buf = [0u8; 2048];
        let mut heap_buf;
        let slice: &mut [u8] = if byte_len <= stack_buf.len() {
            &mut stack_buf[..byte_len]
        } else {
            heap_buf = vec![0u8; byte_len];
            &mut heap_buf
        };

        read_exact_at(file, slice, byte_offset)?;

        let found = binary_search_u48_le(slice, count, target_suffix);
        Ok(if found {
            BlockingResult::Blocked
        } else {
            BlockingResult::NotBlocked
        })
    }
}

/// Streaming `.acep` v1 writer with bounded RAM and automatic external
/// merge-sort when unique hashes exceed the configured memory budget.
pub struct AcepWriter {
    staging_dir: PathBuf,
    max_in_memory_hashes: usize,
    buffer: Vec<u64>,
    run_files: Vec<PathBuf>,
}

impl AcepWriter {
    pub fn new(staging_dir: PathBuf) -> Self {
        Self::with_memory_budget(staging_dir, DEFAULT_WRITER_MAX_IN_MEMORY_HASHES)
    }

    pub fn with_memory_budget(staging_dir: PathBuf, max_in_memory_hashes: usize) -> Self {
        Self {
            staging_dir,
            max_in_memory_hashes: max_in_memory_hashes.max(16),
            buffer: Vec::new(),
            run_files: Vec::new(),
        }
    }

    /// Pushes one host hash. Spills a sorted, deduplicated run to disk if the
    /// in-memory buffer hits its cap.
    pub fn push(&mut self, hash: u64) -> Result<(), AcepError> {
        self.buffer.push(hash);
        if self.buffer.len() >= self.max_in_memory_hashes {
            self.spill_buffer()?;
        }
        Ok(())
    }

    /// Extends the writer with a slice of hashes, spilling as needed.
    pub fn extend_from_slice(&mut self, hashes: &[u64]) -> Result<(), AcepError> {
        for &hash in hashes {
            self.push(hash)?;
        }
        Ok(())
    }

    fn spill_buffer(&mut self) -> Result<(), AcepError> {
        self.buffer.sort_unstable();
        self.buffer.dedup();
        // If heavy deduplication freed most of the buffer, keep accumulating in RAM.
        if self.buffer.len() < (self.max_in_memory_hashes / 2).max(1) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.staging_dir)?;
        let run_path = self
            .staging_dir
            .join(format!(".acep-run-{}.tmp", self.run_files.len()));
        let file = File::create(&run_path)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        for &hash in &self.buffer {
            writer.write_all(&hash.to_le_bytes())?;
        }
        writer.flush()?;
        self.run_files.push(run_path);
        self.buffer.clear();
        Ok(())
    }

    /// Finalizes and writes the `.acep` file at `output_path`, returning the
    /// exact unique entry count. Syncs the file to disk before returning.
    pub fn finish(
        mut self,
        output_path: &Path,
        meta: Option<&AcepMeta>,
        built_at_unix: i64,
        cancel: &AtomicBool,
    ) -> Result<u64, AcepError> {
        if cancel.load(Ordering::Acquire) {
            return Err(AcepError::Cancelled);
        }
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let meta_bytes = match meta {
            Some(meta_value) => {
                let bytes = serde_json::to_vec(meta_value)
                    .map_err(|err| AcepError::InvalidMetadata(err.to_string()))?;
                if bytes.len() > MAX_META_LEN {
                    return Err(AcepError::MetadataTooLarge(bytes.len() as u32));
                }
                bytes
            }
            None => Vec::new(),
        };

        if self.run_files.is_empty() {
            // Fast path: everything fits in RAM, zero temp files!
            self.buffer.sort_unstable();
            self.buffer.dedup();
            if cancel.load(Ordering::Acquire) {
                return Err(AcepError::Cancelled);
            }
            write_acep_from_sorted_slice(
                output_path,
                &self.buffer,
                &meta_bytes,
                built_at_unix,
                cancel,
            )?;
            Ok(self.buffer.len() as u64)
        } else {
            // Spill path: k-way external merge-sort across disk runs + remaining buffer.
            if !self.buffer.is_empty() {
                self.buffer.sort_unstable();
                self.buffer.dedup();
            }
            let count = write_acep_from_runs(
                output_path,
                &self.run_files,
                &self.buffer,
                &meta_bytes,
                built_at_unix,
                cancel,
            )?;
            Ok(count)
        }
    }
}

impl Drop for AcepWriter {
    fn drop(&mut self) {
        for run in &self.run_files {
            let _ = std::fs::remove_file(run);
        }
    }
}

/// Convenience helper: writes an `.acep` v1 file from an unsorted slice of hashes.
pub fn write_acep_from_hashes(
    output_path: &Path,
    hashes: &[u64],
    meta: Option<&AcepMeta>,
    built_at_unix: i64,
) -> Result<u64, AcepError> {
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut sorted = hashes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let meta_bytes = match meta {
        Some(meta_value) => {
            let bytes = serde_json::to_vec(meta_value)
                .map_err(|err| AcepError::InvalidMetadata(err.to_string()))?;
            if bytes.len() > MAX_META_LEN {
                return Err(AcepError::MetadataTooLarge(bytes.len() as u32));
            }
            bytes
        }
        None => Vec::new(),
    };
    let never_cancelled = AtomicBool::new(false);
    write_acep_from_sorted_slice(
        output_path,
        &sorted,
        &meta_bytes,
        built_at_unix,
        &never_cancelled,
    )?;
    Ok(sorted.len() as u64)
}

fn write_acep_from_sorted_slice(
    output_path: &Path,
    sorted_unique: &[u64],
    meta_bytes: &[u8],
    built_at_unix: i64,
    cancel: &AtomicBool,
) -> Result<(), AcepError> {
    let entry_count = sorted_unique.len() as u64;
    let layout = if entry_count < BUCKETED_THRESHOLD {
        AcepLayout::Flat64
    } else {
        AcepLayout::Bucketed16x48
    };

    let padding_len = padding_for_meta(meta_bytes.len());
    let zero_pad = [0u8; 8];

    // Pre-validate size limit before touching disk.
    let mut header = AcepHeader {
        version: ACEP_FORMAT_VERSION,
        layout,
        flags: 0,
        entry_count,
        built_at_unix,
        meta_len: meta_bytes.len() as u32,
        payload_sha256: [0u8; 32],
    };
    let _ = header.expected_file_len()?;

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(output_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut hasher = Sha256::new();

    // Placeholder header (64 zero bytes), overwritten at the end with final SHA-256.
    writer.write_all(&[0u8; ACEP_HEADER_LEN])?;

    writer.write_all(meta_bytes)?;
    hasher.update(meta_bytes);
    if padding_len > 0 {
        writer.write_all(&zero_pad[..padding_len])?;
        hasher.update(&zero_pad[..padding_len]);
    }

    match layout {
        AcepLayout::Flat64 => {
            for (idx, &hash) in sorted_unique.iter().enumerate() {
                if idx & 0xFFFF == 0 && cancel.load(Ordering::Acquire) {
                    return Err(AcepError::Cancelled);
                }
                let bytes = hash.to_le_bytes();
                writer.write_all(&bytes)?;
                hasher.update(bytes);
            }
        }
        AcepLayout::Bucketed16x48 => {
            let mut counts = vec![0u32; BUCKET_COUNT];
            for &hash in sorted_unique {
                counts[(hash >> 48) as usize] += 1;
            }
            let mut running = 0u32;
            let mut raw_offsets = Vec::with_capacity(BUCKET_OFFSETS_BYTES);
            for count in counts {
                raw_offsets.extend_from_slice(&running.to_le_bytes());
                running += count;
            }
            raw_offsets.extend_from_slice(&running.to_le_bytes());
            debug_assert_eq!(u64::from(running), entry_count);

            writer.write_all(&raw_offsets)?;
            hasher.update(&raw_offsets);

            // Chunk 6-byte suffixes (4096 * 6 = 24 KiB) so SHA-256 and BufWriter
            // process full blocks instead of 6-byte calls.
            let mut chunk_buf = Vec::with_capacity(4096 * 6);
            for (idx, &hash) in sorted_unique.iter().enumerate() {
                if idx & 0xFFFF == 0 && cancel.load(Ordering::Acquire) {
                    return Err(AcepError::Cancelled);
                }
                chunk_buf.extend_from_slice(&hash.to_le_bytes()[..6]);
                if chunk_buf.len() == 4096 * 6 {
                    writer.write_all(&chunk_buf)?;
                    hasher.update(&chunk_buf);
                    chunk_buf.clear();
                }
            }
            if !chunk_buf.is_empty() {
                writer.write_all(&chunk_buf)?;
                hasher.update(&chunk_buf);
            }
        }
    }

    writer.flush()?;
    let mut file = writer.into_inner().map_err(|err| err.into_error())?;

    header.payload_sha256 = hasher.finalize().into();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header.encode())?;
    file.sync_all()?;
    Ok(())
}

fn write_acep_from_runs(
    output_path: &Path,
    run_files: &[PathBuf],
    in_mem_run: &[u64],
    meta_bytes: &[u8],
    built_at_unix: i64,
    cancel: &AtomicBool,
) -> Result<u64, AcepError> {
    enum RunSource {
        File(BufReader<File>),
        Memory(usize),
    }

    let mut sources: Vec<RunSource> = Vec::with_capacity(run_files.len() + 1);
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();

    for path in run_files {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
        if let Some(first) = read_u64_opt(&mut reader)? {
            let idx = sources.len();
            sources.push(RunSource::File(reader));
            heap.push(Reverse((first, idx)));
        }
    }
    if !in_mem_run.is_empty() {
        let idx = sources.len();
        sources.push(RunSource::Memory(1));
        heap.push(Reverse((in_mem_run[0], idx)));
    }

    // Stream merged unique hashes into a temporary deduped buffer up to
    // BUCKETED_THRESHOLD; if we stay below the threshold, emit Flat64 directly!
    let mut head_hashes: Vec<u64> = Vec::new();
    let mut last_emitted: Option<u64> = None;

    let mut pop_next = |heap: &mut BinaryHeap<Reverse<(u64, usize)>>,
                        sources: &mut [RunSource]|
     -> Result<Option<u64>, AcepError> {
        while let Some(Reverse((value, src_idx))) = heap.pop() {
            match &mut sources[src_idx] {
                RunSource::File(reader) => {
                    if let Some(next_val) = read_u64_opt(reader)? {
                        heap.push(Reverse((next_val, src_idx)));
                    }
                }
                RunSource::Memory(pos) => {
                    if *pos < in_mem_run.len() {
                        let next_val = in_mem_run[*pos];
                        *pos += 1;
                        heap.push(Reverse((next_val, src_idx)));
                    }
                }
            }
            if last_emitted != Some(value) {
                last_emitted = Some(value);
                return Ok(Some(value));
            }
        }
        Ok(None)
    };

    while (head_hashes.len() as u64) < BUCKETED_THRESHOLD {
        if cancel.load(Ordering::Acquire) {
            return Err(AcepError::Cancelled);
        }
        match pop_next(&mut heap, &mut sources)? {
            Some(hash) => head_hashes.push(hash),
            None => {
                write_acep_from_sorted_slice(
                    output_path,
                    &head_hashes,
                    meta_bytes,
                    built_at_unix,
                    cancel,
                )?;
                return Ok(head_hashes.len() as u64);
            }
        }
    }

    // Reached BUCKETED_THRESHOLD: emit Bucketed16x48 directly to output_path.
    let padding_len = padding_for_meta(meta_bytes.len());
    let zero_pad = [0u8; 8];
    let payload_offset = align8(ACEP_HEADER_LEN as u64 + meta_bytes.len() as u64);

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(output_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);

    // Reserve header, write metadata + padding, reserve bucket offset table.
    writer.write_all(&[0u8; ACEP_HEADER_LEN])?;
    writer.write_all(meta_bytes)?;
    if padding_len > 0 {
        writer.write_all(&zero_pad[..padding_len])?;
    }
    writer.write_all(&vec![0u8; BUCKET_OFFSETS_BYTES])?;

    let mut counts = vec![0u32; BUCKET_COUNT];
    let mut entry_count = 0u64;

    for &hash in &head_hashes {
        counts[(hash >> 48) as usize] += 1;
        writer.write_all(&hash.to_le_bytes()[..6])?;
        entry_count += 1;
    }
    drop(head_hashes);

    let max_bucketed_entries =
        (MAX_PACK_FILE_BYTES.saturating_sub(payload_offset + BUCKET_OFFSETS_BYTES as u64) / 6)
            .min(u64::from(u32::MAX));

    while let Some(hash) = pop_next(&mut heap, &mut sources)? {
        if entry_count & 0xFFFF == 0 && cancel.load(Ordering::Acquire) {
            return Err(AcepError::Cancelled);
        }
        if entry_count >= max_bucketed_entries {
            return Err(AcepError::FileTooLarge(MAX_PACK_FILE_BYTES + 1));
        }
        counts[(hash >> 48) as usize] += 1;
        writer.write_all(&hash.to_le_bytes()[..6])?;
        entry_count += 1;
    }

    writer.flush()?;
    let mut file = writer.into_inner().map_err(|err| err.into_error())?;

    // Validate total file size against 2 GiB cap.
    let mut header = AcepHeader {
        version: ACEP_FORMAT_VERSION,
        layout: AcepLayout::Bucketed16x48,
        flags: 0,
        entry_count,
        built_at_unix,
        meta_len: meta_bytes.len() as u32,
        payload_sha256: [0u8; 32],
    };
    let _ = header.expected_file_len()?;

    // Write finalized bucket offset table at `payload_offset`.
    file.seek(SeekFrom::Start(payload_offset))?;
    let mut running = 0u32;
    let mut raw_offsets = Vec::with_capacity(BUCKET_OFFSETS_BYTES);
    for count in counts {
        raw_offsets.extend_from_slice(&running.to_le_bytes());
        running += count;
    }
    raw_offsets.extend_from_slice(&running.to_le_bytes());
    file.write_all(&raw_offsets)?;

    // Compute payload_sha256 in one sequential streaming read from byte 64 to EOF.
    file.seek(SeekFrom::Start(ACEP_HEADER_LEN as u64))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AcepError::Cancelled);
        }
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }

    header.payload_sha256 = hasher.finalize().into();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header.encode())?;
    file.sync_all()?;
    Ok(entry_count)
}

fn read_and_validate_preamble(file: &mut File) -> Result<(AcepHeader, Option<AcepMeta>), AcepError> {
    let actual_len = file.metadata()?.len();
    if actual_len > MAX_PACK_FILE_BYTES {
        return Err(AcepError::FileTooLarge(actual_len));
    }
    if actual_len < ACEP_HEADER_LEN as u64 {
        return Err(AcepError::FileSizeMismatch {
            expected: ACEP_HEADER_LEN as u64,
            actual: actual_len,
        });
    }

    let mut header_bytes = [0u8; ACEP_HEADER_LEN];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header_bytes)?;
    let header = AcepHeader::decode(&header_bytes)?;

    let expected_len = header.expected_file_len()?;
    if actual_len != expected_len {
        return Err(AcepError::FileSizeMismatch {
            expected: expected_len,
            actual: actual_len,
        });
    }

    let meta = if header.meta_len > 0 {
        let mut meta_buf = vec![0u8; header.meta_len as usize];
        file.read_exact(&mut meta_buf)?;
        let parsed: AcepMeta = serde_json::from_slice(&meta_buf)
            .map_err(|err| AcepError::InvalidMetadata(err.to_string()))?;
        Some(parsed)
    } else {
        None
    };

    let padding_len = header.padding_len();
    if padding_len > 0 {
        let mut pad = [0u8; 8];
        file.read_exact(&mut pad[..padding_len])?;
        if pad[..padding_len].iter().any(|&byte| byte != 0) {
            return Err(AcepError::NonZeroPadding);
        }
    }

    Ok((header, meta))
}

fn parse_and_validate_offsets(
    raw_offsets: &[u8],
    entry_count: u64,
) -> Result<Box<[u32]>, AcepError> {
    let mut offsets = Vec::with_capacity(BUCKET_OFFSETS_LEN);
    for &chunk in raw_offsets.as_chunks::<4>().0 {
        offsets.push(u32::from_le_bytes(chunk));
    }
    if offsets.len() != BUCKET_OFFSETS_LEN {
        return Err(AcepError::InvalidBucketOffsets(
            "unexpected bucket table length".to_string(),
        ));
    }
    if offsets[0] != 0 {
        return Err(AcepError::InvalidBucketOffsets(format!(
            "offsets[0] must be 0, found {}",
            offsets[0]
        )));
    }
    if u64::from(offsets[BUCKET_COUNT]) != entry_count {
        return Err(AcepError::InvalidBucketOffsets(format!(
            "offsets[65536] ({}) != entry_count ({entry_count})",
            offsets[BUCKET_COUNT]
        )));
    }
    for window in offsets.windows(2) {
        if window[0] > window[1] {
            return Err(AcepError::InvalidBucketOffsets(
                "offsets are not monotonic".to_string(),
            ));
        }
    }
    Ok(offsets.into_boxed_slice())
}

fn read_all_bucketed_keys(
    file: &mut File,
    suffixes_offset: u64,
    offsets: &[u32],
) -> Result<Vec<u64>, AcepError> {
    let entry_count = offsets[BUCKET_COUNT] as usize;
    file.seek(SeekFrom::Start(suffixes_offset))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut keys = Vec::with_capacity(entry_count);
    let mut suffix_buf = [0u8; 6];
    for bucket in 0..BUCKET_COUNT {
        let count = (offsets[bucket + 1] - offsets[bucket]) as usize;
        let hi = (bucket as u64) << 48;
        let mut prev_suffix: Option<u64> = None;
        for _ in 0..count {
            reader.read_exact(&mut suffix_buf)?;
            let suffix = decode_u48_le(suffix_buf);
            if let Some(previous) = prev_suffix
                && suffix <= previous
            {
                return Err(AcepError::UnsortedOrDuplicateHashes);
            }
            prev_suffix = Some(suffix);
            keys.push(hi | suffix);
        }
    }
    Ok(keys)
}

#[inline]
fn decode_u48_le(bytes: [u8; 6]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], 0, 0,
    ])
}

#[inline]
fn binary_search_u48_le(slice: &[u8], count: usize, target: u64) -> bool {
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = mid * 6;
        let value = decode_u48_le([
            slice[off],
            slice[off + 1],
            slice[off + 2],
            slice[off + 3],
            slice[off + 4],
            slice[off + 5],
        ]);
        match value.cmp(&target) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    false
}

#[inline]
const fn align8(value: u64) -> u64 {
    (value + 7) & !7
}

#[inline]
const fn padding_for_meta(meta_len: usize) -> usize {
    (8 - (meta_len % 8)) % 8
}

fn read_u64_opt(reader: &mut BufReader<File>) -> Result<Option<u64>, AcepError> {
    let mut buf = [0u8; 8];
    match reader.read_exact(&mut buf) {
        Ok(()) => Ok(Some(u64::from_le_bytes(buf))),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(AcepError::Io(err)),
    }
}

/// Stateless, thread-safe positional read (no cursor mutation, no `Mutex`).
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let bytes_read = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        #[cfg(windows)]
        let bytes_read = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        if bytes_read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF during positional read",
            ));
        }
        buf = &mut buf[bytes_read..];
        offset += bytes_read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta() -> AcepMeta {
        AcepMeta {
            id: "pack-test".to_string(),
            name: Some("Test Pack — Free".to_string()),
        }
    }

    #[test]
    fn flat64_roundtrip_and_determinism() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("a.acep");
        let p2 = dir.path().join("b.acep");
        let hosts = ["blocked.example", "porn.example.com", "gamble.test"];
        let hashes: Vec<u64> = hosts.iter().map(|h| hash_host_u64(h)).collect();
        // Deliberately insert unsorted + duplicates on second write.
        let mut messy = hashes.clone();
        messy.reverse();
        messy.push(hashes[0]);

        let c1 = write_acep_from_hashes(&p1, &hashes, Some(&test_meta()), 1_788_307_200).unwrap();
        let c2 = write_acep_from_hashes(&p2, &messy, Some(&test_meta()), 1_788_307_200).unwrap();
        assert_eq!(c1, 3);
        assert_eq!(c2, 3);
        assert_eq!(
            std::fs::read(&p1).unwrap(),
            std::fs::read(&p2).unwrap(),
            "same inputs must produce byte-identical .acep files"
        );
        // Cross-language golden SHA-256 matching ace-hosts/scripts/build_site_packs.py.
        let flat_digest: [u8; 32] = Sha256::digest(std::fs::read(&p1).unwrap()).into();
        let flat_hex: String = flat_digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            flat_hex,
            "9b91bf83bfc4b18312d5be7098211e3c92625ef7a743b36471c70d66b6238d55"
        );

        let verified = AcepPack::verify(&p1).unwrap();
        assert_eq!(verified.header.layout, AcepLayout::Flat64);
        assert_eq!(verified.header.entry_count, 3);
        assert_eq!(verified.meta.as_ref(), Some(&test_meta()));

        let pack = AcepPack::open(&p1, true).unwrap();
        assert!(!pack.has_prefilter()); // Flat64 stays fully in RAM
        for h in &hosts {
            let uh = hash_host(h);
            assert_eq!(pack.peek_blocking_result(&uh), Some(BlockingResult::Blocked));
            assert_eq!(pack.blocking_result(&uh).unwrap(), BlockingResult::Blocked);
        }
        let absent = hash_host("allowed.example");
        assert_eq!(pack.peek_blocking_result(&absent), Some(BlockingResult::NotBlocked));
        assert_eq!(pack.blocking_result(&absent).unwrap(), BlockingResult::NotBlocked);
    }

    #[test]
    fn bucketed16x48_roundtrip_with_prefilter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.acep");

        // 40_000 unique hashes (> BUCKETED_THRESHOLD = 32_768).
        let hashes: Vec<u64> = (0..40_000u64)
            .map(|i| hash_host_u64(&format!("domain-{i}.example.test")))
            .collect();

        let count = write_acep_from_hashes(&path, &hashes, Some(&test_meta()), 1_788_307_200).unwrap();
        assert_eq!(count, 40_000);
        // Cross-language golden SHA-256 matching ace-hosts/scripts/build_site_packs.py.
        let bucketed_digest: [u8; 32] = Sha256::digest(std::fs::read(&path).unwrap()).into();
        let bucketed_hex: String = bucketed_digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            bucketed_hex,
            "86acd4843561a352599670b44667fe50db6793845fe9b4aa7dfa621269a9ad05"
        );

        let verified = AcepPack::verify(&path).unwrap();
        assert_eq!(verified.header.layout, AcepLayout::Bucketed16x48);
        assert_eq!(verified.header.entry_count, 40_000);

        // Verify compact size: ~6.1 B/entry + 256 KiB offsets.
        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(file_len < 520_000, "unexpectedly large bucketed pack: {file_len}");

        let pack = AcepPack::open(&path, true).unwrap();
        assert!(pack.has_prefilter());

        for i in [0u64, 1, 17, 19_999, 39_999] {
            let uh = hash_host(&format!("domain-{i}.example.test"));
            assert_eq!(pack.blocking_result(&uh).unwrap(), BlockingResult::Blocked);
        }

        let mut fast_rejected = 0usize;
        for i in 0..2_000u64 {
            let uh = hash_host(&format!("safe-{i}.example.org"));
            if pack.peek_blocking_result(&uh) == Some(BlockingResult::NotBlocked) {
                fast_rejected += 1;
            }
            assert_eq!(pack.blocking_result(&uh).unwrap(), BlockingResult::NotBlocked);
        }
        assert!(
            fast_rejected > 1_950,
            "BinaryFuse8 prefilter should reject >97.5% without disk I/O (got {fast_rejected}/2000)"
        );
    }

    #[test]
    fn external_merge_sort_matches_in_memory_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let mem_path = dir.path().join("mem.acep");
        let spill_path = dir.path().join("spill.acep");
        let cancel = AtomicBool::new(false);

        // 40_000 entries (> BUCKETED_THRESHOLD) with duplicates and unsorted order.
        let mut hashes: Vec<u64> = (0..40_000u64)
            .map(|i| hash_host_u64(&format!("spill-{i}.example")))
            .collect();
        hashes.extend_from_within(0..5_000);
        hashes.reverse();

        let c_mem = write_acep_from_hashes(&mem_path, &hashes, Some(&test_meta()), 123_456).unwrap();

        // Force many spills with a tiny 2_000-hash memory budget.
        let mut writer = AcepWriter::with_memory_budget(dir.path().join("runs"), 2_000);
        writer.extend_from_slice(&hashes).unwrap();
        let c_spill = writer
            .finish(&spill_path, Some(&test_meta()), 123_456, &cancel)
            .unwrap();

        assert_eq!(c_mem, 40_000);
        assert_eq!(c_spill, 40_000);
        assert_eq!(
            std::fs::read(&mem_path).unwrap(),
            std::fs::read(&spill_path).unwrap(),
            "external merge-sort must produce byte-identical output to in-memory writer"
        );
        AcepPack::verify(&spill_path).unwrap();
    }

    #[test]
    fn external_merge_sort_flat64_fallback_matches_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let mem_path = dir.path().join("mem-small.acep");
        let spill_path = dir.path().join("spill-small.acep");
        let cancel = AtomicBool::new(false);

        let hashes: Vec<u64> = (0..500u64)
            .map(|i| hash_host_u64(&format!("small-{i}.example")))
            .collect();
        write_acep_from_hashes(&mem_path, &hashes, None, 999).unwrap();

        let mut writer = AcepWriter::with_memory_budget(dir.path().join("runs-small"), 50);
        writer.extend_from_slice(&hashes).unwrap();
        writer.finish(&spill_path, None, 999, &cancel).unwrap();

        assert_eq!(std::fs::read(&mem_path).unwrap(), std::fs::read(&spill_path).unwrap());
    }

    #[test]
    fn verify_rejects_corrupt_magic_version_flags_checksum_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("valid.acep");
        let hashes: Vec<u64> = (0..10u64).map(|i| hash_host_u64(&format!("h{i}.test"))).collect();
        write_acep_from_hashes(&path, &hashes, Some(&test_meta()), 100).unwrap();
        let good = std::fs::read(&path).unwrap();

        // Bad magic
        let mut bad = good.clone();
        bad[0] = b'X';
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::InvalidMagic)));

        // Unsupported version
        let mut bad = good.clone();
        bad[4..6].copy_from_slice(&2u16.to_le_bytes());
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::UnsupportedVersion(2))));

        // Unsupported flags
        let mut bad = good.clone();
        bad[7] = 1;
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::UnsupportedFlags(1))));

        // Corrupt payload byte -> SHA-256 mismatch
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::ChecksumMismatch)));

        // Truncated file
        std::fs::write(&path, &good[..good.len() - 1]).unwrap();
        assert!(matches!(
            AcepPack::verify(&path),
            Err(AcepError::FileSizeMismatch { .. })
        ));
    }

    #[test]
    fn empty_pack_and_layout_threshold_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let empty_path = dir.path().join("empty.acep");
        let count = write_acep_from_hashes(&empty_path, &[], None, 0).unwrap();
        assert_eq!(count, 0);
        let summary = AcepPack::verify(&empty_path).unwrap();
        assert_eq!(summary.header.layout, AcepLayout::Flat64);
        assert_eq!(summary.header.entry_count, 0);
        let empty_pack = AcepPack::open(&empty_path, true).unwrap();
        assert_eq!(
            empty_pack.blocking_result(&hash_host("anything.test")).unwrap(),
            BlockingResult::NotBlocked
        );

        let below_path = dir.path().join("below.acep");
        let below_hashes: Vec<u64> = (0..(BUCKETED_THRESHOLD - 1))
            .map(|idx| hash_host_u64(&format!("b-{idx}.test")))
            .collect();
        write_acep_from_hashes(&below_path, &below_hashes, None, 1).unwrap();
        assert_eq!(AcepPack::inspect(&below_path).unwrap().header.layout, AcepLayout::Flat64);

        let at_path = dir.path().join("at.acep");
        let mut at_hashes = below_hashes;
        at_hashes.push(hash_host_u64("threshold-entry.test"));
        write_acep_from_hashes(&at_path, &at_hashes, None, 1).unwrap();
        assert_eq!(
            AcepPack::inspect(&at_path).unwrap().header.layout,
            AcepLayout::Bucketed16x48
        );
        AcepPack::verify(&at_path).unwrap();
    }

    #[test]
    fn verify_and_open_reject_all_malformed_variants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("malformed.acep");
        let hashes: Vec<u64> = (0..10u64).map(|idx| hash_host_u64(&format!("h{idx}.test"))).collect();
        write_acep_from_hashes(&path, &hashes, Some(&test_meta()), 100).unwrap();
        let good = std::fs::read(&path).unwrap();

        // Unsupported layout
        let mut bad = good.clone();
        bad[6] = 9;
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::UnsupportedLayout(9))));

        // Non-zero reserved field
        let mut bad = good.clone();
        bad[28..32].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::NonZeroReserved(1))));

        // Metadata too large
        let mut bad = good.clone();
        bad[24..28].copy_from_slice(&((MAX_META_LEN as u32) + 1).to_le_bytes());
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::MetadataTooLarge(_))));

        // Flat64 above BUCKETED_THRESHOLD rejected before allocation
        let mut bad = good.clone();
        bad[8..16].copy_from_slice(&BUCKETED_THRESHOLD.to_le_bytes());
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(
            AcepPack::open(&path, false),
            Err(AcepError::FlatLayoutExceedsThreshold(BUCKETED_THRESHOLD))
        ));

        // Trailing garbage (actual > expected)
        let mut bad = good.clone();
        bad.push(0);
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(
            AcepPack::verify(&path),
            Err(AcepError::FileSizeMismatch { .. })
        ));

        // Non-zero padding after metadata (ensure metadata len not multiple of 8)
        let odd_meta = AcepMeta {
            id: "x".to_string(),
            name: None,
        };
        write_acep_from_hashes(&path, &hashes, Some(&odd_meta), 100).unwrap();
        let mut bad = std::fs::read(&path).unwrap();
        let meta_len = u32::from_le_bytes(bad[24..28].try_into().unwrap()) as usize;
        assert_ne!(meta_len % 8, 0);
        bad[64 + meta_len] = 0xFF;
        let recomputed: [u8; 32] = Sha256::digest(&bad[64..]).into();
        bad[32..64].copy_from_slice(&recomputed);
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::NonZeroPadding)));

        // Invalid UTF-8 / JSON metadata
        let mut bad = std::fs::read(&path).unwrap();
        bad[64 + meta_len] = 0;
        bad[64] = b'{';
        bad[65] = b'{';
        let recomputed: [u8; 32] = Sha256::digest(&bad[64..]).into();
        bad[32..64].copy_from_slice(&recomputed);
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(AcepPack::verify(&path), Err(AcepError::InvalidMetadata(_))));

        // Unsorted Flat64 hashes with valid SHA-256 rejected by both verify and open
        write_acep_from_hashes(&path, &[10, 20], None, 100).unwrap();
        let mut bad = std::fs::read(&path).unwrap();
        bad[64..72].copy_from_slice(&20u64.to_le_bytes());
        bad[72..80].copy_from_slice(&10u64.to_le_bytes());
        let recomputed: [u8; 32] = Sha256::digest(&bad[64..]).into();
        bad[32..64].copy_from_slice(&recomputed);
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(
            AcepPack::verify(&path),
            Err(AcepError::UnsortedOrDuplicateHashes)
        ));
        assert!(matches!(
            AcepPack::open(&path, false),
            Err(AcepError::UnsortedOrDuplicateHashes)
        ));
    }

    #[test]
    fn bucketed_large_single_bucket_and_no_prefilter_and_bad_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skewed.acep");

        // Force > 341 entries into bucket 0 (exceeding 2048-byte stack buffer)
        // plus enough total entries to use Bucketed16x48.
        let mut hashes: Vec<u64> = (1..=500u64).collect();
        for idx in 0..BUCKETED_THRESHOLD {
            hashes.push(hash_host_u64(&format!("skew-{idx}.test")));
        }
        write_acep_from_hashes(&path, &hashes, None, 42).unwrap();

        // Open without prefilter and verify heap fallback path for bucket 0.
        let pack_no_fuse = AcepPack::open(&path, false).unwrap();
        assert!(!pack_no_fuse.has_prefilter());
        assert_eq!(
            pack_no_fuse.blocking_result(&UriHash::new(250)).unwrap(),
            BlockingResult::Blocked
        );
        assert_eq!(
            pack_no_fuse.blocking_result(&UriHash::new(501)).unwrap(),
            BlockingResult::NotBlocked
        );

        // Corrupt offsets[0] != 0 with valid SHA-256 -> InvalidBucketOffsets.
        let mut bad = std::fs::read(&path).unwrap();
        bad[64..68].copy_from_slice(&1u32.to_le_bytes());
        let recomputed: [u8; 32] = Sha256::digest(&bad[64..]).into();
        bad[32..64].copy_from_slice(&recomputed);
        std::fs::write(&path, &bad).unwrap();
        assert!(matches!(
            AcepPack::verify(&path),
            Err(AcepError::InvalidBucketOffsets(_))
        ));
    }

    #[test]
    fn writer_respects_cancellation_in_spill_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancelled-spill.acep");
        let cancel = AtomicBool::new(false);
        let mut writer = AcepWriter::with_memory_budget(dir.path().join("runs"), 50);
        for idx in 0..200u64 {
            writer.push(hash_host_u64(&format!("spill-cancel-{idx}.test"))).unwrap();
        }
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            writer.finish(&path, None, 0, &cancel),
            Err(AcepError::Cancelled)
        ));
    }

    #[test]
    fn writer_respects_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancelled.acep");
        let cancel = AtomicBool::new(true);
        let mut writer = AcepWriter::new(dir.path().join("runs"));
        writer.push(hash_host_u64("example.com")).unwrap();
        let res = writer.finish(&path, None, 0, &cancel);
        assert!(matches!(res, Err(AcepError::Cancelled)));
    }
}
