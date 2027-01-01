# ACE Site Pack Binary Format (`ACEP` v1)

This document defines the canonical on-disk and release-archive binary format for ACE site packs (`pack.acep`).

## 1. Design Goals

- **Immutable & compact:** Site packs are read-only at runtime and answer a single query (`contains(host_hash: u64)`). `ACEP` v1 stores exact 64-bit hashes in ~6.1 bytes/entry for large packs and 8 bytes/entry for small packs.
- **Version-bound hashing:** Format version `1` fixes the normalization, hash algorithm, endianness, and payload checksum. No per-file algorithm negotiation is needed.
- **Deterministic builds:** Identical domain sets, metadata, and `built_at_unix` produce byte-for-byte identical `.acep` files across Python (`ace-hosts`) and Rust (`ace-site-packs`).
- **Fail-closed validation:** Unknown versions, flags, reserved bytes, truncated files, non-zero padding, bad bucket monotonicity, or SHA-256 mismatches are rejected outright.

## 2. Release Archive Contract

- Each remote release asset is a `ZIP_DEFLATED` archive (`site-pack-<slug>.zip`) containing a single `pack.acep` file at the archive root.
- Each live local pack directory (`sites_db/<pack-id>/`) contains `pack.acep` (and optionally `.bundled` when seeded offline by the installer).

## 3. Version 1 Fixed Parameters

When `version == 1`, the following rules are fixed:

| Parameter | Value |
| --- | --- |
| Host normalization | Trim `[` and `]`, trim trailing `.`, ASCII lowercase |
| Hash function | `XXH3-64` (`seed = 0`), interpreted as unsigned `u64` |
| Endianness | Little-Endian (`LE`) everywhere |
| Integrity digest | `SHA-256` (32 bytes) |
| Bucketed threshold | `32_768` unique entries (`Flat64` below, `Bucketed16x48` at or above) |
| Maximum file size | `2 GiB` (`2_147_483_648` bytes) |
| Maximum metadata size | `16 KiB` (`16_384` bytes) |

Changing the hash algorithm, checksum, or bucket geometry requires bumping `version`.

## 4. File Layout

```text
+---------------------------------------------------------------+
| Fixed Header (64 bytes, 8-byte aligned)                       |
+---------------------------------------------------------------+
| Optional UTF-8 Canonical JSON Metadata (meta_len bytes)       |
+---------------------------------------------------------------+
| Zero Padding (0..7 bytes) to 8-byte boundary                  |
+---------------------------------------------------------------+
| Payload:                                                      |
|   layout = 0 (Flat64):                                        |
|     [u64; entry_count]  (strictly ascending)                  |
|   layout = 1 (Bucketed16x48):                                 |
|     [u32; 65_537]       (bucket prefix-sum offsets)           |
|     [[u8; 6]; entry_count] (low 48 bits LE, ascending/bucket) |
+---------------------------------------------------------------+
```

### 4.1 Fixed Header (64 bytes)

| Byte Range | Type | Field | Description |
| --- | --- | --- | --- |
| `0..4` | `[u8; 4]` | `magic` | ASCII `ACEP` (`41 43 45 50`) |
| `4..6` | `u16` | `version` | Must be `1` |
| `6` | `u8` | `layout` | `0` = `Flat64`, `1` = `Bucketed16x48` |
| `7` | `u8` | `flags` | Must be `0` in v1 |
| `8..16` | `u64` | `entry_count` | Exact count of unique host hashes |
| `16..24` | `i64` | `built_at_unix` | Build timestamp in UTC Unix seconds |
| `24..28` | `u32` | `meta_len` | Byte length of JSON metadata (`0..=16_384`) |
| `28..32` | `u32` | `reserved` | Must be `0` in v1 |
| `32..64` | `[u8; 32]` | `payload_sha256` | `SHA-256(meta_bytes || zero_padding || payload_bytes)` |

### 4.2 Canonical Metadata JSON

When `meta_len > 0`, the metadata slice is valid UTF-8 JSON encoding an object with sorted keys, no insignificant whitespace, and unescaped UTF-8 characters:

```json
{"id":"pack-adult-free","name":"Adult Websites — Free"}
```

- `id` (string): canonical pack identifier.
- `name` (optional string, omitted when absent): human-readable pack name.

The padding after metadata is `(8 - (meta_len % 8)) % 8` bytes of `0x00`, so `payload_offset = 64 + meta_len + padding` is always 8-byte aligned.

### 4.3 Payload Layouts

#### `Flat64` (`layout = 0`)
- Used for small packs (`entry_count < 32_768`, including `0`).
- Payload size: `entry_count * 8` bytes.
- Stores `entry_count` little-endian `u64` hashes in strictly ascending order (`h[i] < h[i + 1]`).

#### `Bucketed16x48` (`layout = 1`)
- Used for large packs (`entry_count >= 32_768`).
- Payload size: `65_537 * 4 + entry_count * 6` bytes (`262_148 + entry_count * 6`).
- First `65_537` little-endian `u32` values form `offsets`:
  - `offsets[0] == 0`
  - `offsets[65_536] == entry_count`
  - `offsets[b] <= offsets[b + 1]` for every `b` in `0..65_536`.
  - Bucket `b` contains every hash `h` where `(h >> 48) == b`, at indices `offsets[b]..offsets[b + 1]`.
- Immediately after `offsets`, `entry_count` 6-byte little-endian suffixes store `h & 0x0000_FFFF_FFFF_FFFF`, strictly ascending within each bucket.

## 5. Runtime Lookup & Optional In-Memory `BinaryFuse8` Prefilter

- **`Flat64` packs** (at most 256 KiB) are loaded fully into RAM as `Box<[u64]>` and the file handle is closed immediately. Lookups run in-memory via binary search.
- **`Bucketed16x48` packs** load `offsets` (256 KiB) into RAM and keep one read-only file handle using stateless positional reads (`pread` / `seek_read`, lock-free and `unsafe`-free).
- Live `Bucketed16x48` packs optionally build a **3-wise `BinaryFuse8` filter in RAM** (~1.13 bytes/entry, ~0.39% false-positive rate, 0% false-negative rate) from the exact on-disk hashes:
  - The filter is **never serialized into `.acep`** (avoiding cross-language filter divergence and CDN bloat).
  - Negative hits (~99.6% of non-blocked domains) return `NotBlocked` in ~20 ns in RAM with zero syscalls.
  - Positive filter hits verify exact 64-bit membership with a single positional read of the target bucket (~240 bytes average for 2.64M entries).
