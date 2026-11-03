//! Partial files and durable, atomically replaced resume checkpoints.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::segments::{Segment, SegmentPlan};

pub const PART_SUFFIX: &str = "odpart";
pub const META_SUFFIX: &str = "odpart.json";
pub(crate) const WRITE_BUFFER: usize = 1024 * 1024;
/// Bound progress lost between timed checkpoints on fast connections.
const CHECKPOINT_BYTES: u64 = 2 * 1024 * 1024;
const COALESCE_WINDOW: Duration = Duration::from_millis(50);
const MAX_META_BYTES: u64 = 4 * 1024 * 1024;

const fn metadata_version() -> u32 {
    1
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ResumeMeta {
    #[serde(default = "metadata_version")]
    pub version: u32,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    /// Response date supporting a date-only strong validator.
    #[serde(default)]
    pub date: Option<String>,
    /// FTP checkpoints never use HTTP validators; old HTTP state defaults to None.
    #[serde(default)]
    pub ftp: Option<FtpResume>,
    #[serde(default)]
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FtpResume {
    pub checksum: od_core::checksum::Checksum,
}

impl ResumeMeta {
    pub(crate) fn validator(&self) -> Option<crate::validator::Validator<'_>> {
        if self.ftp.is_some() {
            return None;
        }
        crate::validator::select(
            self.etag.as_deref(),
            self.last_modified.as_deref(),
            self.date.as_deref(),
        )
    }
}

pub fn sidecar(dest: &Path, suffix: &str) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn read_meta(path: &Path) -> Option<ResumeMeta> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_META_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_META_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_META_BYTES {
        return None;
    }
    let meta: ResumeMeta = serde_json::from_slice(&bytes).ok()?;
    (meta.version == metadata_version()).then_some(meta)
}

#[derive(Debug, Default)]
pub struct CheckpointMetrics {
    /// Successfully synced and atomically replaced checkpoints.
    pub commits: AtomicU64,
    /// Time waiting for the data and metadata sync, excluding the batch window.
    pub sync_nanos: AtomicU64,
    pub data_sync_nanos: AtomicU64,
    pub metadata_sync_nanos: AtomicU64,
    pub replace_nanos: AtomicU64,
}

pub(crate) struct Checkpoint {
    pub file: Arc<File>,
    pub meta: ResumeMeta,
    pub path: PathBuf,
    lock: tokio::sync::Mutex<()>,
    persisted: AtomicU64,
    initialized: AtomicBool,
    metrics: Arc<CheckpointMetrics>,
    active_connections: Arc<AtomicUsize>,
    written: tokio::sync::Notify,
}

impl Checkpoint {
    pub(crate) fn new(
        file: File,
        meta: ResumeMeta,
        path: PathBuf,
        metrics: Arc<CheckpointMetrics>,
        active_connections: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            file: Arc::new(file),
            meta,
            path,
            lock: tokio::sync::Mutex::new(()),
            persisted: AtomicU64::new(0),
            initialized: AtomicBool::new(false),
            metrics,
            active_connections,
            written: tokio::sync::Notify::new(),
        }
    }

    pub(crate) async fn save(&self, plan: &Mutex<SegmentPlan>, force: bool) -> anyhow::Result<()> {
        self.written.notify_waiters();
        let should_save = || {
            let pending = plan
                .lock()
                .expect("plan lock")
                .completed_bytes()
                .saturating_sub(self.persisted.load(Ordering::Acquire));
            !self.initialized.load(Ordering::Acquire)
                || (pending != 0 && (force || pending >= CHECKPOINT_BYTES))
        };
        if !should_save() {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        if !should_save() {
            return Ok(());
        }
        if !force {
            // Writers crossing the existing byte threshold remain backpressured.
            // A short batch window gathers their completed positional writes,
            // without letting any worker consume another unbounded buffer.
            let deadline = tokio::time::Instant::now() + COALESCE_WINDOW;
            loop {
                let written = self.written.notified();
                tokio::pin!(written);
                written.as_mut().enable();
                let active = self.active_connections.load(Ordering::Acquire).clamp(1, 32);
                let pending = plan
                    .lock()
                    .expect("plan lock")
                    .completed_bytes()
                    .saturating_sub(self.persisted.load(Ordering::Acquire));
                if active == 1 || pending >= active as u64 * WRITE_BUFFER as u64 {
                    break;
                }
                tokio::select! {
                    () = &mut written => {},
                    () = tokio::time::sleep_until(deadline) => break,
                }
            }
        }
        // Snapshot before syncing data. Every byte advertised by this
        // checkpoint has been written by a completed positional write.
        let (segments, completed) = {
            let plan = plan.lock().expect("plan lock");
            (plan.segments(), plan.completed_bytes())
        };
        let meta = ResumeMeta {
            segments,
            ..self.meta.clone()
        };
        let file = self.file.clone();
        let path = self.path.clone();
        let started = Instant::now();
        let temporary = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let parent = parent_dir(&path);
            let mut temporary = tempfile::Builder::new()
                .prefix(".od-checkpoint-")
                .suffix(".tmp")
                .tempfile_in(parent)?;
            temporary.write_all(&serde_json::to_vec(&meta)?)?;
            Ok(temporary)
        })
        .await
        .context("preparing checkpoint task failed")??;
        // Neither sync may publish anything. Even if metadata sync wins the
        // race, recovery still sees the previous checkpoint until both finish.
        let data_task = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let started = Instant::now();
            file.sync_all()?;
            Ok(elapsed_nanos(started))
        });
        let metadata_task = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let started = Instant::now();
            temporary.as_file().sync_all()?;
            Ok((temporary, elapsed_nanos(started)))
        });
        // Always join both tasks, including error paths, before releasing the
        // checkpoint lock or allowing its temporary file to be cleaned up.
        let (data_sync, metadata_sync) = tokio::join!(data_task, metadata_task);
        let data_sync = data_sync
            .context("data sync task failed")?
            .context("syncing partial data")?;
        let (temporary, metadata_sync) = metadata_sync
            .context("metadata sync task failed")?
            .context("syncing temporary checkpoint")?;
        let path = self.path.clone();
        let replace = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let started = Instant::now();
            temporary.persist(&path).map_err(|error| error.error)?;
            sync_directory(parent_dir(&path))?;
            Ok(elapsed_nanos(started))
        })
        .await
        .context("checkpoint task failed")??;
        self.persisted.store(completed, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        self.metrics.commits.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .data_sync_nanos
            .fetch_add(data_sync, Ordering::Relaxed);
        self.metrics
            .metadata_sync_nanos
            .fetch_add(metadata_sync, Ordering::Relaxed);
        self.metrics
            .replace_nanos
            .fetch_add(replace, Ordering::Relaxed);
        self.metrics.sync_nanos.fetch_add(
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        Ok(())
    }
}

fn elapsed_nanos(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

pub(crate) fn create_part_file(
    path: &Path,
    length: Option<u64>,
    allocation: od_core::model::Allocation,
) -> anyhow::Result<File> {
    od_platform::disk::check_space(parent_dir(path), length.unwrap_or(0))?;
    let file = od_platform::disk::open_partial(path, true).context("opening the partial file")?;
    file.set_len(0)?;
    if let Some(length) = length {
        od_platform::disk::allocate(
            &file,
            length,
            allocation == od_core::model::Allocation::Full,
        )
        .context("allocating the partial file")?;
    }
    Ok(file)
}

pub(crate) fn finish(part: &Path, dest: &Path, meta: &Path) -> anyhow::Result<()> {
    let temporary = tempfile::TempPath::try_from_path(part)?;
    if let Err(error) = temporary.persist_noclobber(dest) {
        // TempPath must not delete a resumable download on publication failure.
        let tempfile::PathPersistError { error, path } = error;
        path.keep().map_err(|error| error.error)?;
        return Err(error).context("publishing the completed file without overwriting");
    }
    sync_directory(parent_dir(dest))?;
    match std::fs::remove_file(meta) {
        Ok(()) => sync_directory(parent_dir(meta))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing the completed checkpoint"),
    }
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn finish_replacement(
    part: &Path,
    destination: &Path,
    metadata: &Path,
    replacement: od_core::files::replacement::Replacement,
) -> anyhow::Result<()> {
    replacement.original.check(destination)?;
    let temporary = tempfile::TempPath::try_from_path(part)?;
    if let Err(error) = temporary.persist(destination) {
        let tempfile::PathPersistError { error, path } = error;
        path.keep().map_err(|error| error.error)?;
        return Err(error).context("publishing the verified replacement");
    }
    sync_directory(parent_dir(destination))?;
    match std::fs::remove_file(metadata) {
        Ok(()) => sync_directory(parent_dir(metadata))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing the completed replacement checkpoint"),
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    // tempfile uses MoveFileEx on Windows; directory handles cannot use the
    // portable File::sync_all API. Data and metadata files are synced first.
    Ok(())
}

#[cfg(windows)]
pub(crate) fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn write_all_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    file.write_all_at(data, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_http_checkpoints_load_without_ftp_state_and_protocols_cannot_share_validators() {
        let mut meta: ResumeMeta = serde_json::from_str(r#"{"version":1,"url":"https://example.test/file","total":1,"etag":"\"v1\"","segments":[{"start":0,"done":0,"end":1}]}"#).unwrap();
        assert!(meta.ftp.is_none());
        assert!(meta.validator().is_some());
        meta.ftp = Some(FtpResume {
            checksum: format!("sha256:{}", "a".repeat(64)).parse().unwrap(),
        });
        assert!(meta.validator().is_none());
    }

    fn checkpoint(directory: &Path, total: u64) -> Checkpoint {
        Checkpoint::new(
            File::create(directory.join("partial")).unwrap(),
            ResumeMeta {
                version: metadata_version(),
                url: "https://example.test/file".into(),
                total,
                etag: Some("\"fixture\"".into()),
                last_modified: None,
                date: None,
                ftp: None,
                segments: Vec::new(),
            },
            directory.join("partial.json"),
            Arc::new(CheckpointMetrics::default()),
            Arc::new(AtomicUsize::new(4)),
        )
    }

    #[tokio::test]
    async fn timed_checkpoint_saves_a_small_tail_and_skips_unchanged_progress() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = checkpoint(directory.path(), WRITE_BUFFER as u64);
        let plan = Mutex::new(SegmentPlan::new_assigned(WRITE_BUFFER as u64));
        checkpoint.save(&plan, true).await.unwrap();
        assert_eq!(read_meta(&checkpoint.path).unwrap().segments[0].done, 0);
        let data = vec![0x5a; WRITE_BUFFER];
        write_all_at(&checkpoint.file, &data, 0).unwrap();
        plan.lock().unwrap().record_written(0, WRITE_BUFFER as u64);
        checkpoint.save(&plan, false).await.unwrap();
        assert_eq!(read_meta(&checkpoint.path).unwrap().segments[0].done, 0);
        checkpoint.save(&plan, true).await.unwrap();
        checkpoint.save(&plan, true).await.unwrap();
        let saved = read_meta(&checkpoint.path).unwrap();
        assert!(
            SegmentPlan::from_segments(saved.total, saved.segments)
                .unwrap()
                .is_complete()
        );
        assert_eq!(
            std::fs::read(directory.path().join("partial")).unwrap(),
            data
        );
        assert_eq!(checkpoint.metrics.commits.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn concurrent_writers_share_one_durable_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let length = WRITE_BUFFER as u64;
        let checkpoint = checkpoint(directory.path(), 4 * length);
        let plan = Mutex::new(
            SegmentPlan::from_segments(
                4 * length,
                (0..4)
                    .map(|index| Segment {
                        start: index * length,
                        done: index * length,
                        end: (index + 1) * length,
                    })
                    .collect(),
            )
            .unwrap(),
        );
        checkpoint.save(&plan, true).await.unwrap();
        let barrier = tokio::sync::Barrier::new(4);
        let write = |index: usize| {
            let checkpoint = &checkpoint;
            let plan = &plan;
            let barrier = &barrier;
            async move {
                let bytes = vec![index as u8 + 1; WRITE_BUFFER];
                write_all_at(&checkpoint.file, &bytes, index as u64 * length).unwrap();
                plan.lock()
                    .unwrap()
                    .record_written(index, (index as u64 + 1) * length);
                barrier.wait().await;
                checkpoint.save(plan, false).await.unwrap();
            }
        };
        tokio::join!(write(0), write(1), write(2), write(3));
        let saved = read_meta(&checkpoint.path).unwrap();
        assert!(
            SegmentPlan::from_segments(saved.total, saved.segments)
                .unwrap()
                .is_complete()
        );
        let data = std::fs::read(directory.path().join("partial")).unwrap();
        for (index, bytes) in data.chunks_exact(WRITE_BUFFER).enumerate() {
            assert!(bytes.iter().all(|byte| *byte == index as u8 + 1));
        }
        assert_eq!(checkpoint.metrics.commits.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn failed_checkpoint_can_be_retried_without_advancing_saved_progress() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path(), CHECKPOINT_BYTES);
        let plan = Mutex::new(SegmentPlan::new_assigned(CHECKPOINT_BYTES));
        checkpoint.save(&plan, true).await.unwrap();
        write_all_at(&checkpoint.file, &vec![0x2a; CHECKPOINT_BYTES as usize], 0).unwrap();
        plan.lock().unwrap().record_written(0, CHECKPOINT_BYTES);
        let original = checkpoint.path.clone();
        checkpoint.path = directory
            .path()
            .join("missing-parent")
            .join("checkpoint.json");
        assert!(checkpoint.save(&plan, false).await.is_err());
        assert_eq!(read_meta(&original).unwrap().segments[0].done, 0);
        assert_eq!(checkpoint.metrics.commits.load(Ordering::Relaxed), 1);
        checkpoint.path = original;
        checkpoint.save(&plan, false).await.unwrap();
        assert_eq!(
            read_meta(&checkpoint.path).unwrap().segments[0].done,
            CHECKPOINT_BYTES
        );
        assert_eq!(checkpoint.metrics.commits.load(Ordering::Relaxed), 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn data_sync_failure_never_publishes_the_synced_temporary_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path(), CHECKPOINT_BYTES);
        let plan = Mutex::new(SegmentPlan::new_assigned(CHECKPOINT_BYTES));
        checkpoint.save(&plan, true).await.unwrap();
        write_all_at(&checkpoint.file, &vec![7; CHECKPOINT_BYTES as usize], 0).unwrap();
        plan.lock().unwrap().record_written(0, CHECKPOINT_BYTES);
        // FlushFileBuffers requires write access, even if another handle wrote
        // the data. The temporary metadata still uses its normal writable file.
        checkpoint.file = Arc::new(File::open(directory.path().join("partial")).unwrap());
        assert!(checkpoint.save(&plan, false).await.is_err());
        assert_eq!(read_meta(&checkpoint.path).unwrap().segments[0].done, 0);
        assert_eq!(checkpoint.metrics.commits.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
        checkpoint.file = Arc::new(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.path().join("partial"))
                .unwrap(),
        );
        checkpoint.save(&plan, false).await.unwrap();
        assert_eq!(
            read_meta(&checkpoint.path).unwrap().segments[0].done,
            CHECKPOINT_BYTES
        );
    }
}
