//! Site pack importer.
//!
//! Imports domain blocklists (hosts, wildcard, adblock) into a [`SitePackDB`]:
//! every domain is hashed with XXH3-64 and inserted into `entries.host_hash`
//! in batches of [`INSERT_BATCH_SIZE`].

use super::stream::{SitePackCreationStatus, SitePackImportPhase, SitePackImportStream};
use super::{SitePackFormat, SitePackId, SitePackImportError, SitePackSource, SitePackSourceType};
use crate::core::common::percentage::Percentage;
use crate::core::network_block::site_pack::site_pack_db::{
    EntryModel, NewPackMetaModel, SitePackDB, hash_host_i64,
};

use ace_domain_blocklist::{DomainLineParsingResult, DomainListFormatKind, detect_format};
use async_stream::stream;
use chrono::Utc;
use futures::{StreamExt, stream::BoxStream};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::core::utils::file_download;

/// Number of hashes accumulated before flushing to SQLite (which uses smaller SQL statements).
const INSERT_BATCH_SIZE: usize = 50_000;
/// Number of recycled `Vec<EntryModel>` buffers shared between parser and writer.
const WRITER_BUFFER_POOL_SIZE: usize = 3;
/// A domain/hosts/adblock rule should never need a 16 KiB line. Keep the
/// parser's memory usage independent from the (up to GiB-sized) input file.
const MAX_IMPORT_LINE_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 bytes for an inline list.
const MAX_INLINE_SOURCE_BYTES: usize = 256 * 1024;

/// Aborts a spawned helper task as soon as the owning import stream is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Removes the isolated URL-download temporary directory once both the
/// downloader task (after dropping open file handles) and the parser finish.
struct DownloadDirCleanup(PathBuf);

impl Drop for DownloadDirCleanup {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "failed to clean temporary site pack download directory {}: {error}",
                self.0.display()
            );
        }
    }
}

/// Reads through a newline without ever buffering more than the line cap.
/// Oversized lines are drained in bounded chunks, then skipped by callers.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<(usize, bool)> {
    line.clear();
    let mut bytes_read = 0usize;
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok((bytes_read, oversized));
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let chunk_len = newline.map_or(chunk.len(), |index| index + 1);
        let available = MAX_IMPORT_LINE_BYTES.saturating_sub(line.len());
        let to_copy = available.min(chunk_len);
        line.extend_from_slice(&chunk[..to_copy]);
        oversized |= to_copy < chunk_len;
        bytes_read = bytes_read.saturating_add(chunk_len);
        reader.consume(chunk_len);
        if newline.is_some() {
            return Ok((bytes_read, oversized));
        }
    }
}

/// A bounded producer/consumer pipeline with recycled `Vec<EntryModel>` buffers
/// and cooperative cancellation: parsing never holds a SQLite writer connection,
/// steady-state batches perform zero heap allocations, and cancellation stops
/// the worker promptly without draining queued batches.
struct BatchWriter {
    full_tx: Option<mpsc::Sender<Vec<EntryModel>>>,
    free_rx: mpsc::Receiver<Vec<EntryModel>>,
    cancel: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<Result<WriteStats, crate::db::error::DBError>>>,
}

#[derive(Default)]
struct WriteStats {
    submitted: usize,
    elapsed: Duration,
}

impl BatchWriter {
    fn start(db: SitePackDB) -> Result<Self, SitePackImportError> {
        let (full_tx, mut full_rx) = mpsc::channel::<Vec<EntryModel>>(WRITER_BUFFER_POOL_SIZE);
        let (free_tx, free_rx) = mpsc::channel::<Vec<EntryModel>>(WRITER_BUFFER_POOL_SIZE);
        for _ in 0..WRITER_BUFFER_POOL_SIZE {
            // Start empty so small inline lists stay lightweight; large imports
            // grow up to INSERT_BATCH_SIZE once and recycle those buffers.
            let _ = free_tx.try_send(Vec::new());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker = std::thread::Builder::new()
            .name("ace-site-pack-writer".into())
            .spawn(move || {
                let mut stats = WriteStats::default();
                while let Some(mut batch) = full_rx.blocking_recv() {
                    if worker_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let started = Instant::now();
                    let Some(submitted) = flush_entry_batch(&db, &mut batch, &worker_cancel)?
                    else {
                        break;
                    };
                    stats.submitted += submitted;
                    stats.elapsed += started.elapsed();
                    let _ = free_tx.try_send(batch);
                }
                Ok(stats)
            })
            .map_err(|error| SitePackImportError::DatabaseFailure {
                message: format!("failed to start site pack writer: {error}"),
            })?;
        Ok(Self {
            full_tx: Some(full_tx),
            free_rx,
            cancel,
            worker: Some(worker),
        })
    }

    async fn acquire_batch(&mut self) -> Result<Vec<EntryModel>, SitePackImportError> {
        self.free_rx
            .recv()
            .await
            .ok_or_else(|| SitePackImportError::DatabaseFailure {
                message: "site pack writer stopped before returning a batch buffer".to_string(),
            })
    }

    async fn enqueue(&self, batch: Vec<EntryModel>) -> Result<(), SitePackImportError> {
        if let Some(sender) = &self.full_tx {
            sender
                .send(batch)
                .await
                .map_err(|_| SitePackImportError::DatabaseFailure {
                    message: "site pack writer stopped before accepting a batch".to_string(),
                })
        } else {
            Err(SitePackImportError::DatabaseFailure {
                message: "site pack writer is closed".to_string(),
            })
        }
    }

    async fn finish(mut self) -> Result<WriteStats, SitePackImportError> {
        self.full_tx.take();
        let Some(worker) = self.worker.take() else {
            return Err(SitePackImportError::DatabaseFailure {
                message: "site pack writer already joined".to_string(),
            });
        };
        tokio::task::spawn_blocking(move || {
            worker
                .join()
                .map_err(|_| SitePackImportError::DatabaseFailure {
                    message: "site pack writer panicked".to_string(),
                })?
                .map_err(Into::into)
        })
        .await
        .map_err(|error| SitePackImportError::DatabaseFailure {
            message: format!("failed to await site pack writer shutdown: {error}"),
        })?
    }
}

impl Drop for BatchWriter {
    fn drop(&mut self) {
        // Signal cooperative cancellation so the writer exits immediately
        // instead of draining queued batches, while still guaranteeing the
        // worker has exited before StagedPackCleanup removes the staging dir.
        self.cancel.store(true, Ordering::Release);
        self.full_tx.take();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => warn!(%error, "site pack writer failed during cancellation"),
                Err(_) => warn!("site pack writer panicked during cancellation"),
            }
        }
    }
}

const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const DOWNLOAD_PROGRESS_WEIGHT: f64 = 20.0;

enum DownloadEvent {
    Progress { index: usize, percent: u32 },
    Completed { index: usize },
    Failed(String),
}

/// Lazy streams run concurrently only while polled by the downloader task.
/// Dropping the import stream aborts the task and cancels every request.
fn download_source_stream(
    index: usize,
    source: SitePackSource,
    path: PathBuf,
) -> BoxStream<'static, DownloadEvent> {
    Box::pin(stream! {
        let started = Instant::now();
        let download = file_download::download_large_list_with_limit(
            &source.source,
            path,
            file_download::DEFAULT_MAX_DOWNLOAD_BYTES,
        );
        futures::pin_mut!(download);
        let mut last_percent = 0;
        while let Some(progress) = download.next().await {
            match progress {
                Ok(progress) => {
                    let percent = (progress.into_inner().floor() as u32).min(100);
                    if percent != last_percent {
                        last_percent = percent;
                        yield DownloadEvent::Progress { index, percent };
                    }
                }
                Err(error) => {
                    yield DownloadEvent::Failed(error.to_string());
                    return;
                }
            }
        }
        info!(source_id = %source.id, elapsed_ms = started.elapsed().as_millis(),
            "site pack source download timing");
        yield DownloadEvent::Completed { index };
    })
}

fn compute_overall_progress(
    download_percent_sum: u64,
    url_count: usize,
    parse_percent_sum: f64,
    sources_count: f64,
    download_weight: f64,
) -> f64 {
    let download_fraction = if url_count == 0 {
        0.0
    } else {
        (download_percent_sum as f64 / (url_count as f64 * 100.0)).clamp(0.0, 1.0)
    };
    let parse_fraction = (parse_percent_sum / (sources_count * 100.0)).clamp(0.0, 1.0);
    let parse_weight = 100.0 - download_weight;
    (download_fraction * download_weight + parse_fraction * parse_weight)
        .floor()
        .clamp(0.0, 99.0)
}

pub struct Importer;

impl Importer {
    /// Validate inline content before persistence, without logging its contents.
    pub fn validate_inline_source(
        text: &str,
        format: SitePackFormat,
    ) -> Result<(), SitePackImportError> {
        if text.len() > MAX_INLINE_SOURCE_BYTES {
            return Err(SitePackImportError::ParsingFailure {
                message: format!("Inline list exceeds {MAX_INLINE_SOURCE_BYTES} UTF-8 bytes"),
            });
        }
        let kind = inline_format(text, format);
        if !text.split_inclusive('\n').any(|line| {
            line.len() <= MAX_IMPORT_LINE_BYTES
                && matches!(
                    kind.parse_line(line),
                    Ok(DomainLineParsingResult::Domains(domains)) if !domains.is_empty()
                )
        }) {
            return Err(SitePackImportError::ParsingFailure {
                message: "Inline list contains no valid entries".to_string(),
            });
        }
        Ok(())
    }

    /// Imports the given sources into `db`, reporting progress through the
    /// returned stream.
    ///
    /// The database is rebuilt from scratch: previous entries and metadata
    /// are dropped before the sources are imported. On success a fresh
    /// `pack_meta` row is written with the final entry count.
    pub fn import_sources<'a>(
        db: &'a SitePackDB,
        sources: Vec<SitePackSource>,
        temp_dir: PathBuf,
        site_pack_id: SitePackId,
    ) -> SitePackImportStream<'a> {
        Box::pin(stream! {
            yield SitePackCreationStatus::Started {
                site_pack_id: site_pack_id.clone(),
                progress: Percentage::new(0.0),
                phase: SitePackImportPhase::Initializing,
            };

            for source in &sources {
                if source.source_type == SitePackSourceType::Text
                    && let Err(error) = Self::validate_inline_source(&source.source, source.format)
                {
                    yield Self::failed(error, SitePackImportPhase::Initializing);
                    return;
                }
            }

            let db_for_clear = db.clone();
            match tokio::task::spawn_blocking(move || db_for_clear.clear()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    yield Self::failed(error, SitePackImportPhase::Initializing);
                    return;
                }
                Err(error) => {
                    yield Self::failed(
                        SitePackImportError::DatabaseFailure {
                            message: format!("failed to clear site pack database: {error}"),
                        },
                        SitePackImportPhase::Initializing,
                    );
                    return;
                }
            }

            let mut writer = match BatchWriter::start(db.clone()) {
                Ok(writer) => writer,
                Err(error) => {
                    yield Self::failed(error, SitePackImportPhase::Importing);
                    return;
                }
            };
            let mut entry_batch = match writer.acquire_batch().await {
                Ok(batch) => batch,
                Err(error) => {
                    yield Self::failed(error, SitePackImportPhase::Importing);
                    return;
                }
            };

            let sources_count = sources.len().max(1) as f64;
            let mut local_indices: Vec<usize> = Vec::new();
            let mut url_indices: VecDeque<usize> = VecDeque::new();
            for (index, source) in sources.iter().enumerate() {
                if source.source_type == SitePackSourceType::Url {
                    url_indices.push_back(index);
                } else {
                    local_indices.push(index);
                }
            }
            let url_count = url_indices.len();
            let download_weight = if url_count == 0 {
                0.0
            } else {
                DOWNLOAD_PROGRESS_WEIGHT
            };

            let (download_progress_tx, mut download_progress_rx) = watch::channel(0_u64);
            let (ready_tx, mut ready_rx) =
                mpsc::channel::<Result<usize, String>>(MAX_CONCURRENT_DOWNLOADS);
            // Isolate downloaded URL payloads in their own sibling temp directory
            // with shared RAII cleanup so an aborted download task never races
            // with `StagedPackCleanup` on Windows file-handle locks.
            let download_dir = if url_count > 0 {
                let dir = temp_dir
                    .parent()
                    .unwrap_or(temp_dir.as_path())
                    .join(format!(".{site_pack_id}.downloads-{}", uuid::Uuid::new_v4()));
                if let Err(error) = tokio::fs::create_dir_all(&dir).await {
                    yield Self::failed(io_error(error), SitePackImportPhase::Downloading);
                    return;
                }
                Some(Arc::new(DownloadDirCleanup(dir)))
            } else {
                None
            };
            let _download_task = if let Some(download_dir_guard) = download_dir.clone() {
                let sources_for_download = sources.clone();
                let handle = tokio::spawn(async move {
                    // Declared first so Rust drops `active_downloads` (closing all
                    // open `tokio::fs::File` handles) BEFORE dropping the guard.
                    let _dir_guard = download_dir_guard;
                    let mut active_downloads = futures::stream::SelectAll::new();
                    let mut download_percents = vec![0_u32; sources_for_download.len()];

                    for _ in 0..MAX_CONCURRENT_DOWNLOADS {
                        if let Some(source_index) = url_indices.pop_front() {
                            let source = sources_for_download[source_index].clone();
                            let target_path = _dir_guard.0.join(format!("{}.txt", source.id));
                            active_downloads.push(download_source_stream(
                                source_index,
                                source,
                                target_path,
                            ));
                        }
                    }

                    while let Some(event) = active_downloads.next().await {
                        match event {
                            DownloadEvent::Progress { index, percent } => {
                                download_percents[index] = percent;
                                let sum: u64 =
                                    download_percents.iter().map(|value| u64::from(*value)).sum();
                                let _ = download_progress_tx.send(sum);
                            }
                            DownloadEvent::Completed { index } => {
                                download_percents[index] = 100;
                                let sum: u64 =
                                    download_percents.iter().map(|value| u64::from(*value)).sum();
                                let _ = download_progress_tx.send(sum);
                                if ready_tx.send(Ok(index)).await.is_err() {
                                    return;
                                }
                                if let Some(next_index) = url_indices.pop_front() {
                                    let source = sources_for_download[next_index].clone();
                                    let target_path =
                                        _dir_guard.0.join(format!("{}.txt", source.id));
                                    active_downloads.push(download_source_stream(
                                        next_index,
                                        source,
                                        target_path,
                                    ));
                                }
                            }
                            DownloadEvent::Failed(message) => {
                                let _ = ready_tx.send(Err(message)).await;
                                return;
                            }
                        }
                    }
                });
                Some(AbortOnDrop(handle))
            } else {
                drop(ready_tx);
                None
            };

            let mut local_iter = local_indices.into_iter();
            let mut completed_parse_units = 0.0_f64;
            let mut last_emitted_progress = 0.0_f64;
            let mut progress_closed = url_count == 0;
            let mut total_candidate_hashes: u64 = 0;
            let mut total_enqueue_time = Duration::ZERO;
            let import_started = Instant::now();

            loop {
                let next_source_index = if let Some(local_index) = local_iter.next() {
                    Some(local_index)
                } else {
                    loop {
                        tokio::select! {
                            biased;
                            changed = download_progress_rx.changed(), if !progress_closed => {
                                if changed.is_err() {
                                    progress_closed = true;
                                    continue;
                                }
                                let download_sum = *download_progress_rx.borrow_and_update();
                                let progress = compute_overall_progress(
                                    download_sum,
                                    url_count,
                                    completed_parse_units,
                                    sources_count,
                                    download_weight,
                                );
                                if progress > last_emitted_progress {
                                    last_emitted_progress = progress;
                                    yield Self::in_progress(
                                        &site_pack_id,
                                        Percentage::new(progress),
                                        SitePackImportPhase::Downloading,
                                    );
                                }
                            }
                            ready = ready_rx.recv() => {
                                match ready {
                                    Some(Ok(index)) => {
                                        // Flush any final download percentage update before parsing.
                                        let download_sum = *download_progress_rx.borrow_and_update();
                                        let progress = compute_overall_progress(
                                            download_sum,
                                            url_count,
                                            completed_parse_units,
                                            sources_count,
                                            download_weight,
                                        );
                                        if progress > last_emitted_progress {
                                            last_emitted_progress = progress;
                                            yield Self::in_progress(
                                                &site_pack_id,
                                                Percentage::new(progress),
                                                SitePackImportPhase::Downloading,
                                            );
                                        }
                                        break Some(index);
                                    }
                                    Some(Err(message)) => {
                                        yield Self::failed(
                                            SitePackImportError::DownloadFailure { message },
                                            SitePackImportPhase::Downloading,
                                        );
                                        return;
                                    }
                                    None => break None,
                                }
                            }
                        }
                    }
                };

                let Some(source_index) = next_source_index else {
                    break;
                };

                let source = sources[source_index].clone();
                let file_path = match source.source_type {
                    SitePackSourceType::Url => download_dir
                        .as_ref()
                        .map(|guard| guard.0.join(format!("{}.txt", source.id))),
                    SitePackSourceType::File => Some(PathBuf::from(&source.source)),
                    SitePackSourceType::Text => None,
                };

                // Inline lists use the same bounded streaming parser directly
                // from memory, never as a path or a temporary plaintext file.
                let (kind, total_bytes, mut reader): (
                    _,
                    _,
                    Box<dyn AsyncBufRead + Unpin + Send + '_>,
                ) = if let Some(path) = &file_path {
                    let kind = match source.format {
                        SitePackFormat::Standard => DomainListFormatKind::Hosts,
                        SitePackFormat::WildCardDomains => DomainListFormatKind::Wildcard,
                        SitePackFormat::Auto => {
                            let sample = match read_sample(path).await {
                                Ok(sample) => sample,
                                Err(error) => {
                                    yield Self::failed(error, SitePackImportPhase::Importing);
                                    return;
                                }
                            };
                            detect_format(&sample)
                        }
                    };
                    let file = match tokio::fs::File::open(path).await {
                        Ok(file) => file,
                        Err(error) => {
                            yield Self::failed(io_error(error), SitePackImportPhase::Importing);
                            return;
                        }
                    };
                    let total_bytes = match file.metadata().await {
                        Ok(metadata) => metadata.len(),
                        Err(error) => {
                            yield Self::failed(io_error(error), SitePackImportPhase::Importing);
                            return;
                        }
                    };
                    (
                        kind,
                        total_bytes,
                        Box::new(BufReader::with_capacity(64 * 1024, file)),
                    )
                } else {
                    let kind = inline_format(&source.source, source.format);
                    let total_bytes = source.source.len() as u64;
                    (kind, total_bytes, Box::new(source.source.as_bytes()))
                };

                let mut line_buffer: Vec<u8> = Vec::new();
                let mut consumed_bytes: u64 = 0;
                let mut last_source_percent: u32 = 0;
                let mut bad_encoding_lines: u64 = 0;
                let mut malformed_lines: u64 = 0;

                loop {
                    line_buffer.clear();
                    let (bytes_read, oversized) =
                        match read_bounded_line(&mut reader, &mut line_buffer).await {
                            Ok(result) => result,
                            Err(error) => {
                                yield Self::failed(io_error(error), SitePackImportPhase::Importing);
                                return;
                            }
                        };
                    if bytes_read == 0 {
                        break;
                    }
                    consumed_bytes += bytes_read as u64;
                    if oversized {
                        malformed_lines += 1;
                        continue;
                    }

                    let line = match std::str::from_utf8(&line_buffer) {
                        Ok(line) => line,
                        Err(_) => {
                            bad_encoding_lines += 1;
                            continue;
                        }
                    };

                    match kind.parse_line(line) {
                        Ok(DomainLineParsingResult::Skip) => {}
                        Ok(DomainLineParsingResult::Domains(domains)) => {
                            for domain in domains {
                                entry_batch.push(EntryModel {
                                    host_hash: hash_host_i64(&domain.into_inner()),
                                });
                                total_candidate_hashes += 1;
                                if entry_batch.len() >= INSERT_BATCH_SIZE {
                                    let enqueue_started = Instant::now();
                                    let next_batch = match writer.acquire_batch().await {
                                        Ok(batch) => batch,
                                        Err(error) => {
                                            yield Self::failed(
                                                error,
                                                SitePackImportPhase::Importing,
                                            );
                                            return;
                                        }
                                    };
                                    let full_batch = std::mem::replace(&mut entry_batch, next_batch);
                                    if let Err(error) = writer.enqueue(full_batch).await {
                                        yield Self::failed(error, SitePackImportPhase::Importing);
                                        return;
                                    }
                                    total_enqueue_time += enqueue_started.elapsed();
                                }
                            }
                        }
                        Err(_) => {
                            malformed_lines += 1;
                        }
                    }

                    let source_percent = progress_percent(consumed_bytes, total_bytes);
                    if source_percent != last_source_percent {
                        last_source_percent = source_percent;
                        let download_sum = *download_progress_rx.borrow();
                        let progress = compute_overall_progress(
                            download_sum,
                            url_count,
                            completed_parse_units + f64::from(source_percent),
                            sources_count,
                            download_weight,
                        );
                        if progress > last_emitted_progress {
                            last_emitted_progress = progress;
                            yield Self::in_progress(
                                &site_pack_id,
                                Percentage::new(progress),
                                SitePackImportPhase::Importing,
                            );
                        }
                    }
                }

                completed_parse_units += 100.0;
                if bad_encoding_lines > 0 || malformed_lines > 0 {
                    warn!(
                        source_id = %source.id,
                        "skipped {bad_encoding_lines} non-UTF-8 and {malformed_lines} malformed lines"
                    );
                }

                if source.source_type == SitePackSourceType::Url
                    && let Some(path) = file_path
                {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }

            // Flush any remaining hashes across all sources before finishing the single writer.
            if !entry_batch.is_empty() {
                if let Err(error) = writer.enqueue(entry_batch).await {
                    yield Self::failed(error, SitePackImportPhase::Importing);
                    return;
                }
            }

            let write_stats = match writer.finish().await {
                Ok(stats) => stats,
                Err(error) => {
                    yield Self::failed(error, SitePackImportPhase::Importing);
                    return;
                }
            };
            info!(
                site_pack_id = %site_pack_id,
                sources = sources.len(),
                candidate_hashes = total_candidate_hashes,
                submitted_hashes = write_stats.submitted,
                elapsed_ms = import_started.elapsed().as_millis(),
                enqueue_ms = total_enqueue_time.as_millis(),
                db_write_ms = write_stats.elapsed.as_millis(),
                "site pack import pipeline timing"
            );

            // ── 4. Finalize: write the pack metadata off the async executor ──
            let db_for_finalize = db.clone();
            let site_pack_id_for_meta = site_pack_id.to_string();
            let entry_count = match tokio::task::spawn_blocking(move || {
                let entry_count = db_for_finalize.count_entries()?;
                let pack_meta = NewPackMetaModel {
                    id: site_pack_id_for_meta,
                    format_version: "1.0".to_string(),
                    name: None,
                    entry_count: entry_count as i32,
                    built_at: Utc::now().to_rfc3339(),
                };
                db_for_finalize.insert_pack_meta(pack_meta)?;
                Ok::<i64, crate::db::error::DBError>(entry_count)
            })
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(error)) => {
                    yield Self::failed(error, SitePackImportPhase::Finalizing);
                    return;
                }
                Err(error) => {
                    yield Self::failed(
                        SitePackImportError::DatabaseFailure {
                            message: format!("failed to finalize site pack metadata: {error}"),
                        },
                        SitePackImportPhase::Finalizing,
                    );
                    return;
                }
            };

            info!("site pack {site_pack_id} imported: {entry_count} entries");
            yield SitePackCreationStatus::Completed {
                site_pack_id,
                progress: Percentage::new(100.0),
                phase: SitePackImportPhase::Completed,
            };
        })
    }

    fn in_progress(
        site_pack_id: &SitePackId,
        progress: Percentage,
        phase: SitePackImportPhase,
    ) -> SitePackCreationStatus {
        SitePackCreationStatus::InProgress {
            site_pack_id: site_pack_id.clone(),
            progress,
            phase,
        }
    }

    fn failed(
        error: impl Into<SitePackImportError>,
        phase: SitePackImportPhase,
    ) -> SitePackCreationStatus {
        SitePackCreationStatus::Failed {
            error: error.into().to_string(),
            phase: Some(phase),
        }
    }
}

/// Sort by SQLite's signed INTEGER PRIMARY KEY order, then remove duplicates
/// before binding. This reduces random B-tree writes and repeated SQL work.
/// Returns `Ok(None)` when cancelled cooperatively mid-batch.
fn flush_entry_batch(
    db: &SitePackDB,
    batch: &mut Vec<EntryModel>,
    cancel: &AtomicBool,
) -> Result<Option<usize>, crate::db::error::DBError> {
    if cancel.load(Ordering::Acquire) {
        batch.clear();
        return Ok(None);
    }
    batch.sort_unstable_by_key(|row| row.host_hash);
    batch.dedup_by_key(|row| row.host_hash);
    let count = batch.len();
    let completed = db.insert_entry_models_cancellable(batch, cancel)?;
    batch.clear();
    if completed {
        Ok(Some(count))
    } else {
        Ok(None)
    }
}

fn io_error(error: std::io::Error) -> SitePackImportError {
    SitePackImportError::IoFailure {
        message: error.to_string(),
    }
}

/// Progress as a whole percentage of `consumed` out of `total` bytes.
fn progress_percent(consumed: u64, total: u64) -> u32 {
    if total == 0 {
        return 100;
    }
    (consumed.min(total) as f64 / total as f64 * 100.0) as u32
}

/// Match file sampling, including its line-length cap, for inline data.
fn inline_format(text: &str, format: SitePackFormat) -> DomainListFormatKind {
    match format {
        SitePackFormat::Standard => DomainListFormatKind::Hosts,
        SitePackFormat::WildCardDomains => DomainListFormatKind::Wildcard,
        SitePackFormat::Auto => {
            let sample: String = text
                .split_inclusive('\n')
                .take(ace_domain_blocklist::DETECTION_SAMPLE_LINES)
                .filter(|line| line.len() <= MAX_IMPORT_LINE_BYTES)
                .collect();
            detect_format(&sample)
        }
    }
}

/// Reads up to `DETECTION_SAMPLE_LINES` leading lines of the file.
async fn read_sample(path: &Path) -> Result<String, SitePackImportError> {
    let file = tokio::fs::File::open(path).await.map_err(io_error)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut sample = String::new();
    for _ in 0..ace_domain_blocklist::DETECTION_SAMPLE_LINES {
        let mut line_buffer: Vec<u8> = Vec::new();
        let (bytes_read, oversized) = read_bounded_line(&mut reader, &mut line_buffer)
            .await
            .map_err(io_error)?;
        if bytes_read == 0 {
            break;
        }
        if oversized {
            continue;
        }
        sample.push_str(&String::from_utf8_lossy(&line_buffer));
    }
    Ok(sample)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::network_block::UriHash;
    use crate::core::network_block::site_pack::importer::{
        SitePackFormat, SitePackId, SitePackSource, SitePackSourceId, SitePackSourceType,
    };
    use crate::core::network_block::site_pack::site_pack_db::hash_host;
    use axum::routing::get;
    use std::path::Path;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn test_db(db_path: &Path) -> SitePackDB {
        SitePackDB::from(db_path).expect("failed to create test site pack db")
    }

    fn file_source(path: &str, format: SitePackFormat) -> SitePackSource {
        SitePackSource {
            id: SitePackSourceId::new(Uuid::now_v7()),
            site_pack_id: SitePackId::try_new("test-pack").unwrap(),
            source: path.to_string(),
            source_type: SitePackSourceType::File,
            format,
        }
    }

    fn url_source(url: String, format: SitePackFormat) -> SitePackSource {
        SitePackSource {
            id: SitePackSourceId::new(Uuid::now_v7()),
            site_pack_id: SitePackId::try_new("test-pack").unwrap(),
            source: url,
            source_type: SitePackSourceType::Url,
            format,
        }
    }

    async fn run_import(
        db: &SitePackDB,
        sources: Vec<SitePackSource>,
    ) -> Vec<SitePackCreationStatus> {
        let temp = tempdir().unwrap();
        Importer::import_sources(
            db,
            sources,
            temp.path().to_path_buf(),
            SitePackId::try_new("test-pack").unwrap(),
        )
        .collect()
        .await
    }

    fn text_source(text: &str) -> SitePackSource {
        SitePackSource {
            source_type: SitePackSourceType::Text,
            ..file_source(text, SitePackFormat::Auto)
        }
    }

    #[tokio::test]
    async fn inline_sources_import_and_deduplicate_on_reimport() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let sources = vec![
            text_source("# comment\r\nexample.com\r\nexample.com\ninvalid..com\n"),
            text_source("0.0.0.0 example.com ads.example.com\n"),
            text_source("||tracker.example.com^\n"),
        ];
        for _ in 0..2 {
            let statuses = run_import(&db, sources.clone()).await;
            assert!(matches!(
                statuses.last(),
                Some(SitePackCreationStatus::Completed { .. })
            ));
            assert_eq!(db.count_entries().unwrap(), 3);
            assert_eq!(db.get_entry_count().unwrap(), 3);
            for domain in ["example.com", "ads.example.com", "tracker.example.com"] {
                assert!(db.blocking_result(&hash_host(domain)).unwrap().is_blocked());
            }
        }
    }

    #[tokio::test]
    async fn invalid_inline_sources_fail_before_clearing_existing_entries() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(&db, vec![text_source("example.com")]).await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        for invalid in [
            "",
            "  \n# comment\n",
            "bad..com",
            "https://example.com",
            "@@||example.com^",
        ] {
            let statuses = run_import(&db, vec![text_source(invalid)]).await;
            assert!(matches!(
                statuses.last(),
                Some(SitePackCreationStatus::Failed { .. })
            ));
            assert_eq!(db.count_entries().unwrap(), 1);
        }
        let oversized = " ".repeat(MAX_INLINE_SOURCE_BYTES + 1);
        assert!(Importer::validate_inline_source(&oversized, SitePackFormat::Auto).is_err());
    }

    #[tokio::test]
    async fn inline_sources_survive_database_reopen_and_backup_restore() {
        use crate::db::{
            EngineDB,
            models::{SitePackModel, SitePackSourceModel},
        };
        use crate::manager::network::backup::BackupSitePackSource;

        let temp = tempdir().unwrap();
        let db_path = temp.path().join("engine.db");
        let source = text_source("# my list\r\nexample.com\r\nads.example.com");
        let pack_id = source.site_pack_id.to_string();
        {
            let engine_db = EngineDB::from(&db_path).unwrap();
            engine_db
                .add_local_site_pack_with_sources(
                    &pack_id,
                    "Inline pack",
                    None,
                    None,
                    std::slice::from_ref(&source),
                )
                .unwrap();
        }
        let engine_db = EngineDB::from(&db_path).unwrap();
        let persisted = engine_db
            .get_site_pack_sources(&pack_id)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(persisted.source, source.source);
        assert_eq!(persisted.source_type, "text");
        assert_eq!(persisted.format, "auto");

        let backup = BackupSitePackSource {
            source: persisted.source,
            source_type: persisted.source_type,
            format: persisted.format,
        };
        let json = serde_json::to_string(&backup).unwrap();
        let restored: BackupSitePackSource = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, backup);

        let restored_db = EngineDB::from(&temp.path().join("restored.db")).unwrap();
        let restored_source = SitePackSourceModel {
            id: Uuid::now_v7().to_string(),
            site_pack_id: pack_id.clone(),
            source: restored.source,
            source_type: restored.source_type,
            format: restored.format,
        };
        let pack = SitePackModel {
            id: pack_id.clone(),
            remote_id: None,
            name: "Inline pack".into(),
            description: None,
            requires_pro: true,
            last_updated_at: None,
            version: None,
            is_ignored: false,
            icon: None,
        };
        assert!(
            restored_db
                .restore_missing_site_pack(&pack, &[restored_source])
                .unwrap()
        );
        let row = restored_db
            .get_site_pack_sources(&pack_id)
            .unwrap()
            .pop()
            .unwrap();
        let reconstructed = SitePackSource {
            id: SitePackSourceId::from(Uuid::parse_str(&row.id).unwrap()),
            site_pack_id: SitePackId::try_new(row.site_pack_id).unwrap(),
            source: row.source,
            source_type: row.source_type.parse().unwrap(),
            format: row.format.parse().unwrap(),
        };
        let pack_db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(&pack_db, vec![reconstructed]).await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(pack_db.count_entries().unwrap(), 2);
    }

    #[tokio::test]
    async fn imports_wildcard_file_with_hashes() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(&list_path, "# comment\nexample.com\nads.example.com\n").unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert_eq!(db.get_entry_count().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("ads.example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("not-in-list.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn auto_detects_hosts_format() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "# comment\n0.0.0.0 example.com\n127.0.0.1 www.example.com\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::Auto,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("www.example.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn auto_detects_adblock_format_and_ignores_exceptions() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "[Adblock Plus]\n! Title: Light\n||example.com^\n@@||allowed.com^\n||ads.example.com^\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::Auto,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("allowed.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn inserts_in_batches_of_5000() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        let mut content = String::new();
        for index in 0..12_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 12_000);
        assert!(
            db.blocking_result(&hash_host("domain11999.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[test]
    fn flush_entry_batch_sorts_and_deduplicates_signed_hashes() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let mut batch = vec![
            EntryModel {
                host_hash: u64::MAX as i64,
            },
            EntryModel { host_hash: 1 },
            EntryModel {
                host_hash: u64::MAX as i64,
            },
            EntryModel { host_hash: 0 },
            EntryModel { host_hash: 1 },
        ];
        let cancel = AtomicBool::new(false);

        assert_eq!(flush_entry_batch(&db, &mut batch, &cancel).unwrap(), Some(3));
        assert!(batch.is_empty());
        assert_eq!(db.count_entries().unwrap(), 3);
        for hash in [0, 1, u64::MAX] {
            assert!(
                db.blocking_result(&UriHash::new(hash))
                    .unwrap()
                    .is_blocked()
            );
        }
    }

    #[test]
    fn flush_entry_batch_honors_cooperative_cancellation() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let mut batch: Vec<EntryModel> = (0..1_000)
            .map(|value| EntryModel { host_hash: value })
            .collect();
        let cancel = AtomicBool::new(true);

        assert_eq!(flush_entry_batch(&db, &mut batch, &cancel).unwrap(), None);
        assert!(batch.is_empty());
        assert_eq!(db.count_entries().unwrap(), 0);
    }

    #[tokio::test]
    async fn writer_pipeline_handles_multiple_full_batches_and_duplicates() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("large-list.txt");
        let mut content = String::with_capacity(3_000_000);
        for index in 0..115_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        for index in 0..5_000 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 115_000);
        assert!(
            db.blocking_result(&hash_host("domain114999.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn duplicate_domains_are_ignored() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(&list_path, "example.com\nexample.com\nexample.com\n").unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
    }

    #[tokio::test]
    async fn oversized_line_is_drained_without_unbounded_allocation() {
        let mut data = vec![b'x'; MAX_IMPORT_LINE_BYTES * 128];
        data.extend_from_slice(b"\nexample.com\n");
        let mut reader = BufReader::new(data.as_slice());
        let mut line = Vec::new();
        let (consumed, oversized) = read_bounded_line(&mut reader, &mut line).await.unwrap();
        assert!(oversized);
        assert_eq!(consumed, MAX_IMPORT_LINE_BYTES * 128 + 1);
        assert!(line.capacity() <= MAX_IMPORT_LINE_BYTES * 2);
        let (consumed, oversized) = read_bounded_line(&mut reader, &mut line).await.unwrap();
        assert!(!oversized);
        assert_eq!(consumed, "example.com\n".len());
        assert_eq!(line, b"example.com\n");
    }

    #[tokio::test]
    async fn oversized_host_rule_is_skipped_and_valid_rule_after_it_imported() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("oversized.txt");
        let mut input = vec![b'x'; MAX_IMPORT_LINE_BYTES * 8];
        input.extend_from_slice(b"\nexample.com\n");
        std::fs::write(&list_path, input).unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
    }

    #[tokio::test]
    async fn malformed_lines_are_skipped() {
        // Real-world lists contain bare IPs, underscore domains and odd
        // lines: valid entries must be imported and the rest skipped.
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        std::fs::write(
            &list_path,
            "example.com\n1.0.0.4\n_domainkey.youtube.com\nbad..com\n0.0.0.0 hosts-line.com\n",
        )
        .unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        // example.com, 1.0.0.4 (accepted as an entry) and the underscore
        // domain are imported; "bad..com" and the hosts-format line are
        // skipped.
        assert_eq!(db.count_entries().unwrap(), 3);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("1.0.0.4"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            db.blocking_result(&hash_host("_domainkey.youtube.com"))
                .unwrap()
                .is_blocked()
        );
        assert!(
            !db.blocking_result(&hash_host("hosts-line.com"))
                .unwrap()
                .is_blocked()
        );
    }

    #[tokio::test]
    async fn missing_file_fails_the_import() {
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                temp.path().join("does-not-exist.txt").to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::Failed {
                phase: Some(SitePackImportPhase::Importing),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn reports_progress_and_completion() {
        let temp = tempdir().unwrap();
        let list_path = temp.path().join("list.txt");
        let mut content = String::new();
        for index in 0..200 {
            content.push_str(&format!("domain{index}.com\n"));
        }
        std::fs::write(&list_path, content).unwrap();

        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![file_source(
                list_path.to_str().unwrap(),
                SitePackFormat::WildCardDomains,
            )],
        )
        .await;

        assert!(matches!(
            statuses.first(),
            Some(SitePackCreationStatus::Started { .. })
        ));
        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::InProgress {
                phase: SitePackImportPhase::Importing,
                ..
            }
        )));
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
    }

    #[tokio::test]
    async fn imports_from_url() {
        let router =
            axum::Router::new().route("/list.txt", get(|| async { "example.com\nother.com\n" }));
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/list.txt").unwrap();

        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = run_import(
            &db,
            vec![url_source(url.to_string(), SitePackFormat::WildCardDomains)],
        )
        .await;

        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::InProgress {
                phase: SitePackImportPhase::Downloading,
                ..
            }
        )));
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        assert!(
            db.blocking_result(&hash_host("example.com"))
                .unwrap()
                .is_blocked()
        );
    }
    #[tokio::test]
    async fn downloads_multiple_sources_concurrently_before_importing() {
        let rendezvous = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first = rendezvous.clone();
        let second = rendezvous.clone();
        let router = axum::Router::new()
            .route(
                "/first",
                get(move || {
                    let rendezvous = first.clone();
                    async move {
                        rendezvous.wait().await;
                        "example.com\n"
                    }
                }),
            )
            .route(
                "/second",
                get(move || {
                    let rendezvous = second.clone();
                    async move {
                        rendezvous.wait().await;
                        "second.example\n"
                    }
                }),
            );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let first_url = server.server_url("/first").unwrap();
        let second_url = server.server_url("/second").unwrap();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let statuses = tokio::time::timeout(
            Duration::from_secs(4),
            run_import(
                &db,
                vec![
                    url_source(first_url.to_string(), SitePackFormat::WildCardDomains),
                    url_source(second_url.to_string(), SitePackFormat::WildCardDomains),
                ],
            ),
        )
        .await
        .expect("downloads should overlap rather than wait for each other");
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 2);
        let mut previous = 0.0;
        for status in statuses {
            if let SitePackCreationStatus::InProgress { progress, .. } = status {
                assert!(progress.into_inner() >= previous);
                previous = progress.into_inner();
            }
        }
    }

    #[tokio::test]
    async fn downloading_many_sources_uses_bounded_groups() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let requests = active.clone();
        let maximum = peak.clone();
        let router = axum::Router::new().route(
            "/list",
            get(move || {
                let active = requests.clone();
                let peak = maximum.clone();
                async move {
                    let in_flight = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(in_flight, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    "example.com\n"
                }
            }),
        );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/list").unwrap().to_string();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));
        let sources = (0..5)
            .map(|_| url_source(url.clone(), SitePackFormat::WildCardDomains))
            .collect();
        let statuses = tokio::time::timeout(Duration::from_secs(5), run_import(&db, sources))
            .await
            .unwrap();
        assert!(matches!(
            statuses.last(),
            Some(SitePackCreationStatus::Completed { .. })
        ));
        assert_eq!(db.count_entries().unwrap(), 1);
        assert!(peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_DOWNLOADS);
        let mut previous = 0.0;
        for status in statuses {
            if let SitePackCreationStatus::InProgress { progress, .. } = status {
                assert!(progress.into_inner() >= previous);
                previous = progress.into_inner();
            }
        }
    }

    #[tokio::test]
    async fn http_error_during_import_emits_download_failure() {
        let router = axum::Router::new().route(
            "/error",
            get(|| async { (axum::http::StatusCode::BAD_GATEWAY, "temporary failure") }),
        );
        let server = axum_test::TestServer::builder()
            .transport(axum_test::Transport::HttpRandomPort)
            .build(router);
        let url = server.server_url("/error").unwrap();
        let temp = tempdir().unwrap();
        let db = test_db(&temp.path().join("pack.db"));

        let statuses = run_import(
            &db,
            vec![url_source(url.to_string(), SitePackFormat::WildCardDomains)],
        )
        .await;
        assert!(statuses.iter().any(|status| matches!(
            status,
            SitePackCreationStatus::Failed {
                phase: Some(SitePackImportPhase::Downloading),
                ..
            }
        )));
        assert_eq!(db.count_entries().unwrap(), 0);
    }
}
