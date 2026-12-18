// On only with `LARP_PACKFILE_CACHE=1`.
// Its writer runs below normal, as our per-file blob writers do.
//! Append-only 2-file packfile adapter (`blobs.data` + `blobs.index`) for
//! [`super`] pipeline driver blobs.
//!
//! Replaces up to ~77,500 individual `VICBLOB1` files per scope directory with
//! two crash-safe append-only files while preserving seamless read fallback to
//! existing per-file legacy `VICBLOB1` entries.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use larp_pipeline::{
    PackfileOptions, PackfileShardWriter, PackfileStore, ReadOutcome, WriterHook, packfile_cache_enabled,
};

const PACK_NAME: &str = "blobs";
const SCOPE_DOMAIN: &[u8] = b"larp-gpu-blobs-pack-v1\0";
const MARKER_DOMAIN: &[u8] = b"larp-precompile-record-v4\0";
const MARKER_MADE: &[u8] = b"made";
const MARKER_NONE: &[u8] = b"none";

pub(crate) fn marker_key(identity: &[u8; 32], quad: bool, record: &str, inputs: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(MARKER_DOMAIN);
    h.update(identity);
    h.update(&[u8::from(quad)]);
    h.update(inputs);
    h.update(record.as_bytes());
    *h.finalize().as_bytes()
}

pub(crate) fn made_marker<'a>(blob_names: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut payload = MARKER_MADE.to_vec();
    for name in blob_names {
        payload.extend_from_slice(&key_for_name(name));
    }
    payload
}

pub(crate) fn recorded(
    store: &PackfileStore,
    identity: &[u8; 32],
    quad: bool,
    record: &str,
    inputs: &[u8; 32],
) -> bool {
    let Some(payload) = store.get(&marker_key(identity, quad, record, inputs)) else {
        return false;
    };
    if payload == MARKER_NONE {
        return true;
    }
    let Some(keys) = payload.strip_prefix(MARKER_MADE) else {
        return false;
    };
    !keys.is_empty()
        && keys.len() % 32 == 0
        && keys.chunks_exact(32).all(|key| {
            matches!(store.get_checked(key.try_into().expect("32-byte chunk")), ReadOutcome::Hit(blob) if !blob.is_empty())
        })
}

pub(crate) fn scope_dir(root: &Path, identity: super::WindowsIdentity) -> PathBuf {
    let store = super::Store::new_with_packfile(root, super::Scope::NativeWindows(Some(identity)), false);
    store.entries.expect("a native identity names a scope folder")
}

pub(crate) fn current_scope_dir(root: &Path) -> Option<PathBuf> {
    let identity = (*super::WINDOWS_IDENTITY.get()?)?;
    Some(scope_dir(root, identity))
}

pub(crate) fn open_scope(scope: &Path) -> anyhow::Result<PackfileStore> {
    PackfileStore::open(scope, PACK_NAME, scope_digest(scope))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SinkStats {
    pub(crate) blobs: u64,
    pub(crate) blob_bytes: u64,
    pub(crate) markers: u64,
    pub(crate) failed: u64,
}

struct Sink {
    writer: PackfileShardWriter,
    stats: SinkStats,
    broken: Option<anyhow::Error>,
}

impl Sink {
    fn append(&mut self, key: [u8; 32], payload: &[u8]) -> bool {
        if self.broken.is_some() {
            self.stats.failed += 1;
            return false;
        }
        match self.writer.append(key, payload) {
            Ok(()) => true,
            Err(error) => {
                self.stats.failed += 1;
                self.broken = Some(error);
                false
            }
        }
    }
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

pub(crate) fn open_shard_sink(scope: &Path, tag: &str) -> anyhow::Result<PathBuf> {
    let writer = PackfileShardWriter::create_tagged(scope, PACK_NAME, scope_digest(scope), tag)?;
    let path = writer.path().to_path_buf();
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Sink { writer, stats: SinkStats::default(), broken: None });
    Ok(path)
}

pub(super) fn sink_put(name: &str, blob: &[u8]) -> Option<bool> {
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    let sink = sink.as_mut()?;
    let written = sink.append(key_for_name(name), blob);
    if written {
        sink.stats.blobs += 1;
        sink.stats.blob_bytes += blob.len() as u64;
    }
    Some(written)
}

pub(crate) fn sink_mark(identity: &[u8; 32], quad: bool, record: &str, inputs: &[u8; 32], payload: &[u8]) -> bool {
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sink) = sink.as_mut() else { return false };
    let appended = sink.append(marker_key(identity, quad, record, inputs), payload);
    if appended {
        sink.stats.markers += 1;
    }
    appended
}

pub(crate) fn none_marker() -> &'static [u8] {
    MARKER_NONE
}

pub(crate) fn close_shard_sink() -> Option<anyhow::Result<SinkStats>> {
    let sink = SINK.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    let stats = sink.stats;
    let finished = sink.writer.finish();
    Some(match sink.broken {
        Some(error) => Err(error.context("a shard write failed, later blobs and markers were not written")),
        None => finished.map(|_| stats),
    })
}

/// Returns whether `LARP_PACKFILE_CACHE` is enabled (default OFF).
pub(super) fn enabled() -> bool {
    packfile_cache_enabled()
}

fn scope_digest(dir: &Path) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(SCOPE_DOMAIN);
    if let Some(leaf) = dir.file_name() {
        h.update(leaf.as_encoded_bytes());
    }
    *h.finalize().as_bytes()
}

fn key_for_name(name: &str) -> [u8; 32] {
    *blake3::hash(name.as_bytes()).as_bytes()
}

fn writer_policy() -> WriterHook {
    let set = Mutex::new(false);
    WriterHook(Arc::new(move || {
        let mut set = set.lock().unwrap_or_else(|e| e.into_inner());
        if !*set {
            // Below the title's threads and ours that it waits for, as `super::send`'s writers.
            // SAFETY: a plain call on our own thread.
            unsafe {
                use windows::Win32::System::Threading::*;
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            }
            *set = true;
        }
    }))
}

/// Packfile-backed driver blob store inside a single blob scope directory.
pub(super) struct BlobsPack {
    store: PackfileStore,
}

impl BlobsPack {
    fn options(max_queue_bytes: u64) -> PackfileOptions {
        PackfileOptions {
            max_queue_bytes,
            writer_thread_name: Some("larp-blob-pack".to_owned()),
            before_batch: Some(writer_policy()),
            ..PackfileOptions::default()
        }
    }

    pub(super) fn open(dir: &Path, max_queue_bytes: u64) -> Option<Arc<Self>> {
        match PackfileStore::open_with_options(dir, PACK_NAME, scope_digest(dir), Self::options(max_queue_bytes)) {
            Ok(store) => {
                let st = store.open_stats();
                tracing::debug!(
                    dir = %dir.display(),
                    entries = st.live_entries,
                    data_mb = st.data_bytes >> 20,
                    rebuilt = st.rebuilt_index,
                    merged_shards = st.merged_shards,
                    "pipeline blobs: packfile opened"
                );
                Some(Arc::new(Self { store }))
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    dir = %dir.display(),
                    "pipeline blobs: packfile open failed, falling back to legacy per-file blobs"
                );
                None
            }
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.store.contains(&key_for_name(name))
    }

    pub(super) fn read(&self, name: &str) -> ReadOutcome {
        self.store.get_checked(&key_for_name(name))
    }

    pub(super) fn read_persisted(&self, name: &str, max_payload: usize) -> Option<ReadOutcome> {
        self.store.get_persisted_bounded(&key_for_name(name), max_payload)
    }

    pub(super) fn write(
        &self,
        name: &str,
        blob: &[u8],
        replace: bool,
        patience: Duration,
        may_wait: impl Fn() -> bool,
    ) -> bool {
        self.store.put_bytes_waiting(key_for_name(name), blob, replace, patience, may_wait)
    }

    pub(super) fn read_only(&self) -> bool {
        self.store.is_read_only()
    }

    pub(super) fn failed(&self) -> bool {
        self.store.write_failed()
    }

    pub(super) fn invalidate(&self, name: &str) {
        self.store.delete(key_for_name(name));
    }

    pub(super) fn flush(&self, timeout: Duration) -> bool {
        matches!(self.store.flush_timeout(timeout), Ok(true))
    }

    #[cfg(test)]
    pub(super) fn flush_blocking(&self) {
        self.store.flush().expect("packfile flush");
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.store.len()
    }
}
