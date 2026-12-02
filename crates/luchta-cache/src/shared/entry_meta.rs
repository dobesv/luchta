//! Per-entry meta objects for the shared cache.
//!
//! Meta (the run record, captured stdout/stderr, and reports) is keyed by
//! `input_key`, not by `outputs_hash`. Bundling it into the outputs blob made
//! every task with no outputs collide on a single object, because
//! `combined_outputs_hash(&[])` is a constant. See issue #278.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::atomicio::atomic_write;
#[cfg(unix)]
use super::paths::sharded_key;
use super::paths::sharded_path;
use super::SharedCachePaths;
use crate::serialization::{decode, encode};
use crate::store::ReportInput;

/// Schema version for the on-disk entry meta object.
pub const ENTRY_META_SCHEMA_VERSION: u32 = 3;
/// Maximum compressed entry metadata size embedded directly in a
/// snapshot. Larger entries retain the fallback `entries/` object.
pub const INLINE_ENTRY_META_MAX_BYTES: usize = 16 * 1024;
/// Maximum resident size of metadata retained inline in the merged snapshot
/// index. This guards highly-compressible metadata from expanding into a large
/// long-lived allocation while preserving the 16 KiB compressed wire cutoff.
pub(crate) const INLINE_ENTRY_META_MAX_RESIDENT_BYTES: usize = 1024 * 1024;

const ENTRY_META_ZSTD_LEVEL: i32 = 3;
pub(crate) const ENTRY_META_FILE_EXTENSION: &str = "postcard";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryReport {
    pub filename: String,
    pub mime_type: String,
    pub content: String,
}

/// Everything about a cached run except the output files themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryMeta {
    pub schema_version: u32,
    /// Points at `blobs/ab/cd/<outputs_hash>.tar.zst`. All-zero-length output sets
    /// share one hash, which is why meta cannot live inside that blob.
    pub outputs_hash: [u8; 32],
    /// Whether an outputs blob was actually written for this entry.
    ///
    /// Authoritative bit set by `store` from `write_outputs_blob`'s result.
    /// Do not re-derive this from `record.outputs.is_empty()`: a task can
    /// declare an output path and still produce nothing (all `FileEntry`s
    /// `absent: true`), in which case `record.outputs` is non-empty but no
    /// blob was ever written. Restore must not stat/pull a blob that will
    /// never exist.
    pub has_outputs: bool,
    /// Postcard-encoded `TaskRunRecord`.
    pub record: Vec<u8>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub reports: Vec<EntryReport>,
}

/// Approximate heap and inline storage retained by an [`EntryMeta`].
///
/// The calculation includes every variable-length payload and the fixed
/// report descriptors. Allocator bookkeeping is deliberately excluded; the
/// result is used as a conservative content budget, not a memory profiler.
#[must_use]
pub(crate) fn entry_meta_resident_bytes(meta: &EntryMeta) -> usize {
    meta.record
        .len()
        .saturating_add(meta.stdout.len())
        .saturating_add(meta.stderr.len())
        .saturating_add(std::mem::size_of_val(meta))
        .saturating_add(
            meta.reports
                .len()
                .saturating_mul(std::mem::size_of::<EntryReport>()),
        )
        .saturating_add(meta.reports.iter().fold(0_usize, |total, report| {
            total
                .saturating_add(report.filename.len())
                .saturating_add(report.mime_type.len())
                .saturating_add(report.content.len())
        }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryMetaWriteResult {
    Written,
    AlreadyExists,
}

impl EntryMeta {
    pub(super) fn decode_record(&self) -> Option<crate::TaskRunRecord> {
        (self.schema_version == ENTRY_META_SCHEMA_VERSION)
            .then_some(self.record.as_slice())
            .and_then(crate::record::decode_record)
    }
}

impl From<&ReportInput> for EntryReport {
    fn from(value: &ReportInput) -> Self {
        Self {
            filename: value.filename.clone(),
            mime_type: value.mime_type.clone(),
            content: value.content.clone(),
        }
    }
}

impl From<EntryReport> for ReportInput {
    fn from(value: EntryReport) -> Self {
        Self {
            filename: value.filename,
            mime_type: value.mime_type,
            content: value.content,
        }
    }
}

/// Local path of the meta object: `<shared>/entries/ab/cd/<input_key>.postcard`.
#[must_use]
pub fn entry_meta_path(paths: &SharedCachePaths, input_key: &[u8; 32]) -> PathBuf {
    sharded_path(&paths.entries_dir, input_key, ENTRY_META_FILE_EXTENSION)
}

/// Key of the meta object relative to `entries/`: `ab/cd/<input_key>.postcard`.
#[cfg(unix)]
pub(crate) fn entry_meta_key(input_key: &[u8; 32]) -> String {
    sharded_key(input_key, ENTRY_META_FILE_EXTENSION)
}

/// Encode meta to its on-disk representation: Postcard, then zstd.
pub fn encode_entry_meta(meta: &EntryMeta) -> io::Result<Vec<u8>> {
    let raw = encode(meta).map_err(io::Error::other)?;
    zstd::encode_all(raw.as_slice(), ENTRY_META_ZSTD_LEVEL)
}

/// Write meta for `input_key`, keeping any existing object.
///
/// First writer wins, matching `SnapshotStore::merge_entry`'s idempotent-noop
/// semantics. Re-running the same task produces a record that differs only in
/// timings, so rewriting would churn the remote for no gain.
pub fn write_entry_meta(
    paths: &SharedCachePaths,
    input_key: &[u8; 32],
    meta: &EntryMeta,
) -> io::Result<EntryMetaWriteResult> {
    let path = entry_meta_path(paths, input_key);
    if path.exists() {
        // TOCTOU is tolerated: concurrent writers for the same input_key are idempotent
        // because identical input_key means equivalent content anyway.
        return Ok(EntryMetaWriteResult::AlreadyExists);
    }
    let encoded = encode_entry_meta(meta)?;
    atomic_write(&path, &encoded).map_err(io::Error::other)?;
    Ok(EntryMetaWriteResult::Written)
}

/// Read meta for `input_key`. Returns `None` when absent, unreadable, corrupt,
/// or written by a future schema version — all of which degrade to a cache miss.
pub fn read_entry_meta(paths: &SharedCachePaths, input_key: &[u8; 32]) -> Option<EntryMeta> {
    let bytes = fs::read(entry_meta_path(paths, input_key)).ok()?;
    let raw = zstd::decode_all(bytes.as_slice()).ok()?;
    let meta: EntryMeta = decode(&raw).ok()?;
    (meta.schema_version == ENTRY_META_SCHEMA_VERSION).then_some(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::paths::open_shared_paths;
    use tempfile::TempDir;

    fn sample_meta() -> EntryMeta {
        EntryMeta {
            schema_version: ENTRY_META_SCHEMA_VERSION,
            outputs_hash: [7; 32],
            has_outputs: true,
            record: vec![1, 2, 3, 4],
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            reports: vec![EntryReport {
                filename: "lint.json".to_string(),
                mime_type: "application/json".to_string(),
                content: "{}".to_string(),
            }],
        }
    }

    #[test]
    fn write_then_read_round_trips() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [3; 32];

        let result = write_entry_meta(&paths, &input_key, &sample_meta()).unwrap();
        assert_eq!(result, EntryMetaWriteResult::Written);

        let read_back = read_entry_meta(&paths, &input_key).expect("meta should be readable");
        assert_eq!(read_back, sample_meta());
    }

    #[test]
    fn write_stores_entry_under_two_hash_prefix_directories() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let mut input_key = [5; 32];
        input_key[0] = 0x9c;
        input_key[1] = 0x0e;

        write_entry_meta(&paths, &input_key, &sample_meta()).unwrap();

        // Spelled out so this pins the on-disk layout (#1196):
        // `entries/<h[0..2]>/<h[2..4]>/<h>.postcard`.
        let hex = crate::shared::hex_hash(input_key);
        assert!(hex.starts_with("9c0e"));
        let expected = temp
            .path()
            .join("entries")
            .join("9c")
            .join("0e")
            .join(format!("{hex}.postcard"));
        assert!(expected.is_file(), "missing {}", expected.display());
        #[cfg(unix)]
        assert_eq!(entry_meta_key(&input_key), format!("9c/0e/{hex}.postcard"));
        assert_eq!(
            fs::read_dir(&paths.entries_dir).unwrap().count(),
            1,
            "nothing should be written flat in entries/"
        );
    }

    #[test]
    fn read_returns_none_when_absent() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        assert!(read_entry_meta(&paths, &[9; 32]).is_none());
    }

    #[test]
    fn read_returns_none_when_corrupt() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [4; 32];
        crate::shared::tests::write_fixture(&entry_meta_path(&paths, &input_key), b"not zstd");
        assert!(read_entry_meta(&paths, &input_key).is_none());
    }

    #[test]
    fn entry_meta_misses_on_truncation_trailing_bytes_or_schema_mismatch() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [4; 32];
        let path = entry_meta_path(&paths, &input_key);
        let mut meta = sample_meta();
        meta.schema_version = ENTRY_META_SCHEMA_VERSION - 1;
        crate::shared::tests::write_fixture(&path, encode_entry_meta(&meta).unwrap());
        assert!(read_entry_meta(&paths, &input_key).is_none());

        let mut raw = encode(&sample_meta()).unwrap();
        write_raw_entry(&path, &raw[..raw.len() - 1]);
        assert!(read_entry_meta(&paths, &input_key).is_none());
        raw.push(0);
        write_raw_entry(&path, &raw);
        assert!(read_entry_meta(&paths, &input_key).is_none());
    }

    #[test]
    fn entry_meta_schema_is_3_and_rejects_shipped_older_versions() {
        // Literal on purpose: schema 2 shipped in v0.3.10 with flat
        // `entries/<key>.postcard` keys, and #1196 relies on this bump.
        assert_eq!(ENTRY_META_SCHEMA_VERSION, 3);
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [6; 32];
        let path = entry_meta_path(&paths, &input_key);
        for old_version in [1, 2] {
            let mut meta = sample_meta();
            meta.schema_version = old_version;
            crate::shared::tests::write_fixture(&path, encode_entry_meta(&meta).unwrap());
            assert!(
                read_entry_meta(&paths, &input_key).is_none(),
                "schema {old_version} entry must not decode"
            );
        }
    }

    fn write_raw_entry(path: &std::path::Path, raw: &[u8]) {
        fs::write(path, zstd::encode_all(raw, ENTRY_META_ZSTD_LEVEL).unwrap()).unwrap();
    }

    #[test]
    fn legacy_entry_cannot_block_a_write_at_the_same_key() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [3; 32];
        // Legacy `.bin` entries predate sharding and sit flat in `entries/`.
        let legacy_path = paths
            .entries_dir
            .join(format!("{}.bin", blake3::Hash::from(input_key).to_hex()));
        let legacy = include_bytes!("../../tests/fixtures/legacy-bincode/entry.bin");
        fs::write(&legacy_path, legacy).unwrap();
        assert!(read_entry_meta(&paths, &input_key).is_none());

        let meta = sample_meta();
        assert_eq!(
            write_entry_meta(&paths, &input_key, &meta).unwrap(),
            EntryMetaWriteResult::Written
        );
        assert_eq!(read_entry_meta(&paths, &input_key), Some(meta));
        assert_eq!(fs::read(legacy_path).unwrap(), legacy);
    }

    #[test]
    fn second_write_is_idempotent_and_keeps_first() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();
        let input_key = [5; 32];

        write_entry_meta(&paths, &input_key, &sample_meta()).unwrap();

        let mut second = sample_meta();
        second.stdout = b"different".to_vec();
        let result = write_entry_meta(&paths, &input_key, &second).unwrap();

        assert_eq!(result, EntryMetaWriteResult::AlreadyExists);
        assert_eq!(read_entry_meta(&paths, &input_key).unwrap().stdout, b"out");
    }

    #[test]
    fn distinct_input_keys_do_not_collide() {
        let temp = TempDir::new().unwrap();
        let paths = open_shared_paths(temp.path()).unwrap();

        let mut a = sample_meta();
        a.stdout = b"task-a".to_vec();
        let mut b = sample_meta();
        b.stdout = b"task-b".to_vec();

        // Same outputs_hash — this is the #278 scenario.
        assert_eq!(a.outputs_hash, b.outputs_hash);

        write_entry_meta(&paths, &[1; 32], &a).unwrap();
        write_entry_meta(&paths, &[2; 32], &b).unwrap();

        assert_eq!(read_entry_meta(&paths, &[1; 32]).unwrap().stdout, b"task-a");
        assert_eq!(read_entry_meta(&paths, &[2; 32]).unwrap().stdout, b"task-b");
    }

    /// Zstd block type of the first block in a frame: 0 = `Raw_Block`,
    /// 1 = `RLE_Block`, 2 = `Compressed_Block`, 3 = reserved.
    ///
    /// Layout: 4-byte magic, 1-byte frame header descriptor, 1-byte window
    /// descriptor, then a 3-byte little-endian block header whose bit 0 is
    /// `last_block` and bits 1-2 are `block_type`.
    fn first_block_type(frame: &[u8]) -> u8 {
        let block_header =
            u32::from(frame[6]) | (u32::from(frame[7]) << 8) | (u32::from(frame[8]) << 16);
        ((block_header >> 1) & 0b11) as u8
    }

    #[test]
    fn decodes_zstd_payload_written_by_previous_version() {
        // Captured from zstd 0.13 at ENTRY_META_ZSTD_LEVEL. Decoding must keep
        // working across zstd major bumps or every existing shared-cache entry
        // becomes unreadable.
        //
        // The payload is a short phrase repeated 32 times, deliberately
        // repetitive so that zstd actually compresses it into a
        // `Compressed_Block` instead of storing it literally as a
        // `Raw_Block`. A short, low-entropy fixture would let this test pass
        // while only exercising frame parsing and a byte copy, never the
        // Huffman/FSE/sequence decode path where a real cross-version
        // frame-format break would show up.
        const LEGACY_FRAME_HEX: &str = "28b52ffd00588d010084026c756368746120656e747279206d6574612\
            0636f6d7061746962696c6974792066697874757265200100a866fdaa0c";

        let bytes: Vec<u8> = (0..LEGACY_FRAME_HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&LEGACY_FRAME_HEX[i..i + 2], 16).unwrap())
            .collect();

        const COMPRESSED_BLOCK: u8 = 2;
        assert_eq!(
            first_block_type(&bytes),
            COMPRESSED_BLOCK,
            "fixture must contain a Compressed_Block, not a Raw_Block or RLE_Block \u{2014} a \
             short or low-entropy payload here would only exercise frame parsing, silently \
             losing coverage of the Huffman/FSE decode path"
        );

        let raw = zstd::decode_all(bytes.as_slice()).expect("legacy frame should decode");
        assert_eq!(
            raw,
            "luchta entry meta compatibility fixture "
                .repeat(32)
                .as_bytes()
        );
    }
}
