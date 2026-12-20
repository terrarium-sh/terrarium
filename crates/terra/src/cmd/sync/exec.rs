use super::SyncDirection;
use super::plan::PlanAction;
use super::scan::{checked_host_path, meta_mtime_nanos, meta_mtime_secs, optional_metadata};
use super::security::{
    printable_guest_error, to_guest_mode, to_safe_mode, validate_download_symlink_target,
};
use crate::sys;
use crate::vm::image;
use anyhow::{Context, Result};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};
use terra_protocol::{
    MAX_SYNC_FILE_BYTES, SyncReply, SyncRequest, read_frame_async, write_frame_async,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const COPY_STALL_TIMEOUT: Duration = Duration::from_mins(1);
pub(super) const COPY_DATA_TIMEOUT: Duration = Duration::from_hours(1);

pub(super) async fn read_reply(stream: &mut (impl AsyncRead + Unpin)) -> Result<SyncReply> {
    let reply = tokio::time::timeout(COPY_STALL_TIMEOUT, read_frame_async(stream))
        .await
        .context("waiting for agent reply")?
        .context("reading agent reply")?
        .ok_or_else(|| anyhow::anyhow!("agent closed connection without replying"))?;
    match reply {
        SyncReply::Err(err) => anyhow::bail!("guest: {}", printable_guest_error(&err)),
        other => Ok(other),
    }
}

async fn expect_success(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &SyncRequest,
    what: &str,
) -> Result<()> {
    send_request(stream, request).await?;
    match read_reply(stream).await? {
        SyncReply::Success => Ok(()),
        other => anyhow::bail!("expected Success after {what}, got {other:?}"),
    }
}

pub(super) async fn send_request(
    stream: &mut (impl AsyncWrite + Unpin),
    req: &SyncRequest,
) -> Result<()> {
    tokio::time::timeout(COPY_STALL_TIMEOUT, write_frame_async(stream, req))
        .await
        .context("waiting to send sync request frame")?
        .context("sending sync request frame")
}

async fn write_file_data(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    tokio::time::timeout(COPY_STALL_TIMEOUT, stream.write_all(bytes))
        .await
        .context("waiting to send file data to agent")?
        .context("sending file data to agent")
}

async fn read_file_data(stream: &mut (impl AsyncRead + Unpin), bytes: &mut [u8]) -> Result<usize> {
    tokio::time::timeout(COPY_STALL_TIMEOUT, stream.read(bytes))
        .await
        .context("waiting for file data from agent")?
        .context("receiving file data from agent")
}

fn install_host_symlink(target: &str, destination: &Path) -> Result<()> {
    let parent = destination.parent().context("symlink has no parent")?;
    let (staging, _) = sys::reserve_staging_directory(parent, "terra-sync")?;
    let temporary = staging.join("link");
    let result = (|| -> Result<()> {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &temporary)?;
        #[cfg(windows)]
        {
            if parent.join(target).is_dir() {
                std::os::windows::fs::symlink_dir(target, &temporary)?;
            } else {
                std::os::windows::fs::symlink_file(target, &temporary)?;
            }
        }
        std::fs::rename(&temporary, destination)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temporary);
    #[cfg(windows)]
    let _ = std::fs::remove_dir(&temporary);
    let _ = std::fs::remove_dir(&staging);
    result
}

fn update_host_metadata(path: &Path, mode: u32, mtime_secs: i64, mtime_nanos: u32) -> Result<()> {
    let file = sys::open_entry_no_follow(path)
        .with_context(|| format!("opening {} for its metadata", path.display()))?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        !metadata.file_type().is_symlink() && (metadata.is_file() || metadata.is_dir()),
        "cannot update metadata of {}: not a regular file or directory",
        path.display()
    );
    anyhow::ensure!(
        !metadata.is_file() || sys::file_link_count(&file)? <= 1,
        "cannot update metadata of hard-linked file {}; replace it with an independent copy before syncing",
        path.display()
    );
    sys::set_open_file_mode(&file, to_safe_mode(mode))?;
    file.set_times(terra_protocol::sync_file_times(mtime_secs, mtime_nanos)?)
        .with_context(|| format!("setting timestamp on {}", path.display()))
}

async fn send_file_into_guest(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    mut file: std::fs::File,
    host_path: &Path,
    rel_path: &str,
    meta: &std::fs::Metadata,
    deadline: Instant,
) -> Result<u64> {
    let size = meta.len();
    anyhow::ensure!(
        size <= MAX_SYNC_FILE_BYTES,
        "file {} is {size} bytes, past the {} GiB sync limit",
        host_path.display(),
        MAX_SYNC_FILE_BYTES >> 30
    );
    let mtime_secs = meta_mtime_secs(meta);
    let mtime_nanos = meta_mtime_nanos(meta);
    let mode = to_guest_mode(meta);

    send_request(
        stream,
        &SyncRequest::WriteFile {
            relative_path: rel_path.to_string(),
            size,
            mode,
            mtime_secs,
            mtime_nanos,
        },
    )
    .await?;

    match read_reply(stream).await? {
        SyncReply::WriteFileReady => {}
        other => anyhow::bail!("expected WriteFileReady from agent, got {other:?}"),
    }

    let mut buf = vec![0u8; 16 * 1024];
    let mut sent = 0u64;
    while sent < size {
        if Instant::now() >= deadline {
            anyhow::bail!("file transfer ran past data transfer limit");
        }
        let want = usize::min(buf.len(), usize::try_from(size - sent).unwrap_or(buf.len()));
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => {
                anyhow::bail!(
                    "{} shrank while being transferred (read {sent} of {size} bytes)",
                    host_path.display()
                );
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context(format!("reading {}", host_path.display())),
        };
        write_file_data(stream, &buf[..n]).await?;
        sent += n as u64;
    }

    let after = file.metadata()?;
    anyhow::ensure!(
        after.len() == size && after.modified()? == meta.modified()?,
        "source changed while transferring; retry with a quiet source"
    );
    expect_success(stream, &SyncRequest::CommitFile, "file transfer").await?;
    Ok(sent)
}

async fn fetch_file_from_guest(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    guest_rel_path: &str,
    dst_full_path: &Path,
    expected: &(u64, u32, i64, u32),
    deadline: Instant,
) -> Result<u64> {
    send_request(
        stream,
        &SyncRequest::ReadFile {
            relative_path: guest_rel_path.to_string(),
        },
    )
    .await?;

    let (size, mode, mtime_secs, mtime_nanos) = match read_reply(stream).await? {
        SyncReply::ReadFileReady {
            size,
            mode,
            mtime_secs,
            mtime_nanos,
        } => (size, mode, mtime_secs, mtime_nanos),
        other => anyhow::bail!("expected ReadFileReady from agent, got {other:?}"),
    };

    anyhow::ensure!(
        (size, mode & 0o777, mtime_secs, mtime_nanos) == *expected,
        "guest file metadata changed since planning; retry with a quiet source"
    );
    if let Some(parent) = dst_full_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }

    let mut staged = image::StagedFile::new(dst_full_path)?;
    let file = staged.file_mut();
    let mut buf = vec![0u8; 16 * 1024];
    let mut received = 0u64;
    while received < size {
        anyhow::ensure!(
            Instant::now() < deadline,
            "file transfer ran past data transfer limit"
        );
        let want = usize::min(
            buf.len(),
            usize::try_from(size - received).unwrap_or(buf.len()),
        );
        let n = read_file_data(stream, &mut buf[..want]).await?;
        anyhow::ensure!(
            n != 0,
            "transfer of {guest_rel_path} ended after {received} of {size} promised bytes"
        );
        image::write_sparse_chunk(file, &buf[..n])
            .with_context(|| format!("writing to {}", dst_full_path.display()))?;
        received += n as u64;
    }
    file.set_len(size)
        .with_context(|| format!("sizing {}", dst_full_path.display()))?;
    sys::set_open_file_mode(file, to_safe_mode(mode))
        .with_context(|| format!("setting permissions on {}", dst_full_path.display()))?;
    anyhow::ensure!(
        matches!(read_reply(stream).await?, SyncReply::Success),
        "guest did not confirm completed file transfer"
    );
    file.set_times(terra_protocol::sync_file_times(mtime_secs, mtime_nanos)?)?;
    staged.commit()?;

    Ok(size)
}

#[derive(Default)]
pub(super) struct SyncStats {
    pub(super) copied_count: usize,
    pub(super) metadata_updated_count: usize,
    pub(super) deleted_count: usize,
    pub(super) skipped_count: usize,
    pub(super) transferred_bytes: u64,
}

struct DirToCreate<'a> {
    rel_path: &'a str,
    mode: u32,
}

enum TransferItem<'a> {
    File {
        rel_path: &'a str,
        expected: (u64, u32, i64, u32),
    },
    Symlink {
        rel_path: &'a str,
        target: &'a str,
    },
}

struct MetadataUpdate<'a> {
    rel_path: &'a str,
    mode: u32,
    mtime_secs: i64,
    mtime_nanos: u32,
}

impl<'a> MetadataUpdate<'a> {
    const fn new(rel_path: &'a str, (mode, mtime_secs, mtime_nanos): (u32, i64, u32)) -> Self {
        Self {
            rel_path,
            mode,
            mtime_secs,
            mtime_nanos,
        }
    }

    fn request(&self) -> SyncRequest {
        SyncRequest::UpdateMetadata {
            relative_path: self.rel_path.to_owned(),
            mode: self.mode,
            mtime_secs: self.mtime_secs,
            mtime_nanos: self.mtime_nanos,
        }
    }
}

struct Deletion<'a> {
    rel_path: &'a str,
    is_dir: bool,
}

fn dry_run_report(
    create_dirs: &[DirToCreate<'_>],
    transfers_and_symlinks: &[TransferItem<'_>],
    file_meta_updates: &[MetadataUpdate<'_>],
    deletions: &[Deletion<'_>],
    dir_meta_updates: &[MetadataUpdate<'_>],
) -> SyncStats {
    let mut stats = SyncStats::default();
    for dir in create_dirs {
        let rel = crate::render::escape_printable(dir.rel_path);
        eprintln!("terra: [dry-run] mkdir {rel}");
    }
    for item in transfers_and_symlinks {
        stats.copied_count += 1;
        match item {
            TransferItem::File { rel_path, expected } => {
                let size = expected.0;
                stats.transferred_bytes += size;
                let rel = crate::render::escape_printable(rel_path);
                eprintln!("terra: [dry-run] copy {rel} ({size} bytes)");
            }
            TransferItem::Symlink { rel_path, target } => {
                let target = crate::render::escape_printable(target);
                let rel = crate::render::escape_printable(rel_path);
                eprintln!("terra: [dry-run] symlink {rel} -> {target}");
            }
        }
    }
    for update in file_meta_updates {
        stats.metadata_updated_count += 1;
        let rel = crate::render::escape_printable(update.rel_path);
        eprintln!("terra: [dry-run] chmod/mtime {rel}");
    }
    for deletion in deletions {
        stats.deleted_count += 1;
        let kind = if deletion.is_dir { "dir" } else { "file" };
        let rel = crate::render::escape_printable(deletion.rel_path);
        eprintln!("terra: [dry-run] rm {kind} {rel}");
    }
    for update in dir_meta_updates {
        let rel = crate::render::escape_printable(update.rel_path);
        eprintln!("terra: [dry-run] dir mtime {rel}");
    }
    stats
}

async fn execute_create_dirs(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    create_dirs: &[DirToCreate<'_>],
    direction: SyncDirection<'_>,
) -> Result<()> {
    for DirToCreate { rel_path, mode } in create_dirs {
        match direction {
            SyncDirection::HostToGuest { .. } => {
                let request = SyncRequest::CreateDir {
                    relative_path: (*rel_path).to_owned(),
                    mode: *mode,
                };
                expect_success(stream, &request, "CreateDir").await?;
            }
            SyncDirection::GuestToHost { target } => {
                let dir_path = checked_host_path(target, rel_path)?;
                if let Some(meta) = optional_metadata(&dir_path)? {
                    anyhow::ensure!(meta.is_dir(), "destination directory is a file or symlink");
                }
                std::fs::create_dir_all(&dir_path)
                    .with_context(|| format!("creating directory {}", dir_path.display()))?;
            }
        }
    }
    Ok(())
}

fn open_planned_upload(
    source: &Path,
    rel_path: &str,
    expected: &(u64, u32, i64, u32),
) -> Result<(std::path::PathBuf, std::fs::File, std::fs::Metadata)> {
    let local_file = checked_host_path(source, rel_path)?;
    // see an_upload_keeps_the_opened_file_if_swapped_for_a_link_before_write_file_ready
    let file = sys::open_regular_file_for_read_no_follow(&local_file)
        .with_context(|| format!("opening {}", local_file.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", local_file.display()))?;
    anyhow::ensure!(
        (
            meta.len(),
            to_guest_mode(&meta),
            meta_mtime_secs(&meta),
            meta_mtime_nanos(&meta)
        ) == *expected,
        "host source changed since planning"
    );
    Ok((local_file, file, meta))
}

async fn execute_transfers_and_symlinks(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    transfers_and_symlinks: &[TransferItem<'_>],
    direction: SyncDirection<'_>,
    deadline: Instant,
    stats: &mut SyncStats,
) -> Result<()> {
    for item in transfers_and_symlinks {
        stats.copied_count += 1;
        match (item, direction) {
            (TransferItem::File { rel_path, expected }, SyncDirection::HostToGuest { source }) => {
                let (local_file, file, meta) = open_planned_upload(source, rel_path, expected)?;
                let sent =
                    send_file_into_guest(stream, file, &local_file, rel_path, &meta, deadline)
                        .await?;
                stats.transferred_bytes += sent;
            }
            (
                TransferItem::File { rel_path, expected },
                SyncDirection::GuestToHost {
                    target: host_target,
                },
            ) => {
                let local_file = checked_host_path(host_target, rel_path)?;
                let received =
                    fetch_file_from_guest(stream, rel_path, &local_file, expected, deadline)
                        .await?;
                stats.transferred_bytes += received;
            }
            (TransferItem::Symlink { rel_path, target }, SyncDirection::HostToGuest { .. }) => {
                let request = SyncRequest::CreateSymlink {
                    relative_path: (*rel_path).to_owned(),
                    target: (*target).to_owned(),
                };
                expect_success(stream, &request, "CreateSymlink").await?;
            }
            (
                TransferItem::Symlink { rel_path, target },
                SyncDirection::GuestToHost {
                    target: host_target,
                },
            ) => {
                validate_download_symlink_target(rel_path, target)?;
                let link_path = checked_host_path(host_target, rel_path)?;
                if let Some(parent) = link_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                install_host_symlink(target, &link_path)?;
            }
        }
    }
    Ok(())
}

async fn execute_metadata_updates(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    updates: &[MetadataUpdate<'_>],
    direction: SyncDirection<'_>,
    what: &str,
) -> Result<()> {
    for update in updates {
        match direction {
            SyncDirection::HostToGuest { .. } => {
                expect_success(stream, &update.request(), what).await?;
            }
            SyncDirection::GuestToHost { target } => {
                let local_path = checked_host_path(target, update.rel_path)?;
                update_host_metadata(
                    &local_path,
                    update.mode,
                    update.mtime_secs,
                    update.mtime_nanos,
                )?;
            }
        }
    }
    Ok(())
}

async fn execute_file_meta_updates(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    file_meta_updates: &[MetadataUpdate<'_>],
    direction: SyncDirection<'_>,
    stats: &mut SyncStats,
) -> Result<()> {
    stats.metadata_updated_count += file_meta_updates.len();
    execute_metadata_updates(stream, file_meta_updates, direction, "UpdateMetadata").await
}

async fn execute_deletions(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    deletions: &[Deletion<'_>],
    direction: SyncDirection<'_>,
    stats: &mut SyncStats,
) -> Result<()> {
    for Deletion { rel_path, is_dir } in deletions {
        stats.deleted_count += 1;
        match direction {
            SyncDirection::HostToGuest { .. } => {
                let request = SyncRequest::RemoveEntry {
                    relative_path: (*rel_path).to_owned(),
                };
                expect_success(stream, &request, "RemoveEntry").await?;
            }
            SyncDirection::GuestToHost { target } => {
                let target = checked_host_path(target, rel_path)?;
                if *is_dir {
                    std::fs::remove_dir(&target)
                        .with_context(|| format!("removing directory {}", target.display()))?;
                } else {
                    std::fs::remove_file(&target)
                        .with_context(|| format!("removing file {}", target.display()))?;
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn execute_plan(
    actions: &[PlanAction],
    direction: SyncDirection<'_>,
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    is_dry_run: bool,
) -> Result<SyncStats> {
    let mut stats = SyncStats::default();
    let deadline = Instant::now() + COPY_DATA_TIMEOUT;

    let mut create_dirs = Vec::new();
    let mut transfers_and_symlinks = Vec::new();
    let mut file_meta_updates = Vec::new();
    let mut deletions = Vec::new();
    let mut dir_meta_updates = Vec::new();

    for action in actions {
        match action {
            PlanAction::CreateDir { rel_path, mode } => {
                create_dirs.push(DirToCreate {
                    rel_path,
                    mode: *mode,
                });
            }
            PlanAction::TransferFile {
                rel_path,
                size,
                mode,
                mtime_secs,
                mtime_nanos,
            } => {
                transfers_and_symlinks.push(TransferItem::File {
                    rel_path,
                    expected: (*size, *mode, *mtime_secs, *mtime_nanos),
                });
            }
            PlanAction::CreateSymlink { rel_path, target } => {
                transfers_and_symlinks.push(TransferItem::Symlink { rel_path, target });
            }
            PlanAction::UpdateFileMetadata {
                rel_path,
                mode,
                mtime_secs,
                mtime_nanos,
            } => {
                file_meta_updates.push(MetadataUpdate::new(
                    rel_path,
                    (*mode, *mtime_secs, *mtime_nanos),
                ));
            }
            PlanAction::RemoveEntry { rel_path, is_dir } => {
                deletions.push(Deletion {
                    rel_path,
                    is_dir: *is_dir,
                });
            }
            PlanAction::UpdateDirMetadata {
                rel_path,
                mode,
                mtime_secs,
                mtime_nanos,
            } => {
                dir_meta_updates.push(MetadataUpdate::new(
                    rel_path,
                    (*mode, *mtime_secs, *mtime_nanos),
                ));
            }
            PlanAction::Skip { .. } => {
                stats.skipped_count += 1;
            }
        }
    }

    create_dirs.sort_by_key(|dir| dir.rel_path.len());
    deletions.sort_by_key(|deletion| std::cmp::Reverse(deletion.rel_path.len()));
    dir_meta_updates.sort_by_key(|update| std::cmp::Reverse(update.rel_path.len()));

    if is_dry_run {
        return Ok(SyncStats {
            skipped_count: stats.skipped_count,
            ..dry_run_report(
                &create_dirs,
                &transfers_and_symlinks,
                &file_meta_updates,
                &deletions,
                &dir_meta_updates,
            )
        });
    }

    execute_create_dirs(stream, &create_dirs, direction).await?;
    execute_transfers_and_symlinks(
        stream,
        &transfers_and_symlinks,
        direction,
        deadline,
        &mut stats,
    )
    .await?;
    execute_file_meta_updates(stream, &file_meta_updates, direction, &mut stats).await?;
    execute_deletions(stream, &deletions, direction, &mut stats).await?;
    execute_metadata_updates(
        stream,
        &dir_meta_updates,
        direction,
        "directory UpdateMetadata",
    )
    .await?;

    expect_success(stream, &SyncRequest::EndSession, "EndSession").await?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{PendingPeer, peer};
    use super::*;

    /// A guest can swap a planned entry for a link through a writable share, so a
    /// metadata update changes the entry itself and refuses a link in its place.
    #[test]
    #[cfg(unix)]
    fn metadata_updates_refuse_a_link_in_place_of_the_entry() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let outside = scratch.path().join("outside");
        std::fs::write(&outside, b"private").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = scratch.path().join("planned");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(update_host_metadata(&link, 0o755, 200, 0).is_err());
        let after = std::fs::metadata(&outside).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        assert_ne!(meta_mtime_secs(&after), 200);

        // A file its owner may only write still takes the planned metadata.
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o200)).unwrap();
        update_host_metadata(&outside, 0o644, 200, 0).unwrap();
        let after = std::fs::metadata(&outside).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o644);
        assert_eq!(meta_mtime_secs(&after), 200);
    }

    /// A guest can swap a planned upload, or a directory above it, for a link through a
    /// writable share, so the send refuses a link in either place before it reads anything,
    /// even when the file the link reaches matches the plan.
    #[tokio::test]
    #[cfg(unix)]
    async fn an_upload_refuses_a_link_in_place_of_the_planned_file() {
        let scratch = tempfile::tempdir().unwrap();
        let outside = scratch.path().join("outside");
        std::fs::write(&outside, b"private").unwrap();
        let source = scratch.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("planned")).unwrap();
        let named = std::fs::metadata(&outside).unwrap();
        let actions = [PlanAction::TransferFile {
            rel_path: "planned".into(),
            size: named.len(),
            mode: to_guest_mode(&named),
            mtime_secs: meta_mtime_secs(&named),
            mtime_nanos: meta_mtime_nanos(&named),
        }];
        let Err(error) = execute_plan(
            &actions,
            SyncDirection::HostToGuest { source: &source },
            &mut peer(&[]),
            false,
        )
        .await
        else {
            panic!("an upload through a link was sent");
        };
        assert!(error.to_string().contains("opening"), "{error:#}");

        std::os::unix::fs::symlink(scratch.path(), source.join("sub")).unwrap();
        let nested = [PlanAction::TransferFile {
            rel_path: "sub/outside".into(),
            size: named.len(),
            mode: to_guest_mode(&named),
            mtime_secs: meta_mtime_secs(&named),
            mtime_nanos: meta_mtime_nanos(&named),
        }];
        let Err(error) = execute_plan(
            &nested,
            SyncDirection::HostToGuest { source: &source },
            &mut peer(&[]),
            false,
        )
        .await
        else {
            panic!("an upload through a symlink ancestor was sent");
        };
        assert!(
            error
                .to_string()
                .contains("sync parent must be a directory"),
            "{error:#}"
        );
    }

    /// A guest receives `WriteFile` before replying `WriteFileReady`, giving it a window to swap
    /// the source entry for a symlink. Opening the regular file without following links before
    /// `WriteFile` ensures the transfer reads the planned file instead of the link target.
    #[tokio::test]
    #[cfg(unix)]
    async fn an_upload_keeps_the_opened_file_if_swapped_for_a_link_before_write_file_ready() {
        use terra_protocol::{read_frame_async, write_frame_async};

        let scratch = tempfile::tempdir().unwrap();
        let outside = scratch.path().join("outside");
        std::fs::write(&outside, b"private!").unwrap();
        let source = scratch.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let planned = source.join("planned");
        std::fs::write(&planned, b"original").unwrap();
        let meta = std::fs::symlink_metadata(&planned).unwrap();
        let actions = [PlanAction::TransferFile {
            rel_path: "planned".into(),
            size: meta.len(),
            mode: to_guest_mode(&meta),
            mtime_secs: meta_mtime_secs(&meta),
            mtime_nanos: meta_mtime_nanos(&meta),
        }];
        let (mut host, mut guest) = tokio::io::duplex(4096);
        let swap_and_receive = tokio::spawn(async move {
            let request: SyncRequest = read_frame_async(&mut guest).await.unwrap().unwrap();
            assert!(matches!(request, SyncRequest::WriteFile { .. }));
            std::fs::remove_file(&planned).unwrap();
            std::os::unix::fs::symlink(&outside, &planned).unwrap();
            write_frame_async(&mut guest, &SyncReply::WriteFileReady)
                .await
                .unwrap();
            let mut uploaded = [0u8; 8];
            guest.read_exact(&mut uploaded).await.unwrap();
            let commit: SyncRequest = read_frame_async(&mut guest).await.unwrap().unwrap();
            assert!(matches!(commit, SyncRequest::CommitFile));
            write_frame_async(&mut guest, &SyncReply::Success)
                .await
                .unwrap();
            let end: SyncRequest = read_frame_async(&mut guest).await.unwrap().unwrap();
            assert!(matches!(end, SyncRequest::EndSession));
            write_frame_async(&mut guest, &SyncReply::Success)
                .await
                .unwrap();
            uploaded
        });
        execute_plan(
            &actions,
            SyncDirection::HostToGuest { source: &source },
            &mut host,
            false,
        )
        .await
        .unwrap();
        assert_eq!(&swap_and_receive.await.unwrap(), b"original");
    }

    #[tokio::test]
    async fn download_metadata_does_not_modify_hard_links_outside_the_tree() {
        let scratch = tempfile::tempdir().unwrap();
        let outside = scratch.path().join("outside");
        let root = scratch.path().join("destination");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, b"private").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(&outside)
            .unwrap()
            .set_times(terra_protocol::sync_file_times(100, 0).unwrap())
            .unwrap();
        std::fs::hard_link(&outside, root.join("file")).unwrap();
        let before = std::fs::metadata(&outside).unwrap();
        let updates = [(String::from("file"), 0o755, 200, 0)];
        let error = execute_file_meta_updates(
            &mut peer(&[]),
            &[MetadataUpdate {
                rel_path: &updates[0].0,
                mode: updates[0].1,
                mtime_secs: updates[0].2,
                mtime_nanos: updates[0].3,
            }],
            SyncDirection::GuestToHost { target: &root },
            &mut SyncStats::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("hard-linked"), "{error:#}");
        let after = std::fs::metadata(&outside).unwrap();
        assert_eq!(before.permissions(), after.permissions());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        std::fs::remove_file(root.join("file")).unwrap();
        std::fs::copy(&outside, root.join("file")).unwrap();
        update_host_metadata(&root.join("file"), 0o755, 200, 0).unwrap();
        update_host_metadata(&root, 0o755, 200, 0).unwrap();
        assert_eq!(
            meta_mtime_secs(&std::fs::metadata(root.join("file")).unwrap()),
            200
        );
        assert_eq!(
            std::fs::metadata(&outside).unwrap().modified().unwrap(),
            before.modified().unwrap()
        );
    }

    #[tokio::test]
    async fn interrupted_download_preserves_destination_and_suppresses_deletion() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("file");
        let extra = scratch.path().join("extra");
        std::fs::write(&file, b"old").unwrap();
        std::fs::write(&extra, b"keep").unwrap();
        let actions = [
            PlanAction::TransferFile {
                rel_path: "file".into(),
                size: 5,
                mode: 0o644,
                mtime_secs: 100,
                mtime_nanos: 0,
            },
            PlanAction::RemoveEntry {
                rel_path: "extra".into(),
                is_dir: false,
            },
        ];
        let mut guest = peer(&[SyncReply::ReadFileReady {
            size: 5,
            mode: 0o644,
            mtime_secs: 100,
            mtime_nanos: 0,
        }]);
        guest.0.get_mut().extend(b"bad");
        assert!(
            execute_plan(
                &actions,
                SyncDirection::GuestToHost {
                    target: scratch.path(),
                },
                &mut guest,
                false
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read(file).unwrap(), b"old");
        assert_eq!(std::fs::read(extra).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn download_requires_the_planned_metadata_and_completion_reply() {
        let scratch = tempfile::tempdir().unwrap();
        let destination = scratch.path().join("file");
        std::fs::write(&destination, b"old").unwrap();
        let expected = (3, 0o644, 100, 0);
        for size in [3, 4] {
            let mut guest = peer(&[SyncReply::ReadFileReady {
                size,
                mode: 0o644,
                mtime_secs: 100,
                mtime_nanos: 0,
            }]);
            guest.0.get_mut().extend(b"new");
            assert!(
                fetch_file_from_guest(
                    &mut guest,
                    "file",
                    &destination,
                    &expected,
                    Instant::now() + COPY_DATA_TIMEOUT
                )
                .await
                .is_err()
            );
            assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        }
    }

    #[tokio::test]
    async fn download_replaces_a_destination_with_a_maximum_length_name() {
        let scratch = tempfile::tempdir().unwrap();
        let destination = scratch.path().join("x".repeat(255));
        std::fs::write(&destination, b"old").unwrap();
        let mut guest = peer(&[SyncReply::ReadFileReady {
            size: 3,
            mode: 0o644,
            mtime_secs: 100,
            mtime_nanos: 0,
        }]);
        guest.0.get_mut().extend(b"new");
        guest
            .0
            .get_mut()
            .extend(peer(&[SyncReply::Success]).0.into_inner());
        assert_eq!(
            fetch_file_from_guest(
                &mut guest,
                "file",
                &destination,
                &(3, 0o644, 100, 0),
                Instant::now() + COPY_DATA_TIMEOUT,
            )
            .await
            .unwrap(),
            3
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn canceled_download_preserves_destination_and_removes_the_staged_file() {
        let scratch = tempfile::tempdir().unwrap();
        let destination = scratch.path().join("file");
        std::fs::write(&destination, b"old").unwrap();
        let replies = [SyncReply::ReadFileReady {
            size: 3,
            mode: 0o644,
            mtime_secs: 100,
            mtime_nanos: 0,
        }];
        let destination_for_task = destination.clone();
        let (blocked_sender, blocked) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            fetch_file_from_guest(
                &mut PendingPeer {
                    peer: peer(&replies),
                    blocked: Some(blocked_sender),
                },
                "file",
                &destination_for_task,
                &(3, 0o644, 100, 0),
                Instant::now() + COPY_DATA_TIMEOUT,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), blocked)
            .await
            .expect("download never reached its pending read")
            .expect("download task ended before its pending read");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 2);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn failed_symlink_creation_preserves_the_previous_destination() {
        let scratch = tempfile::tempdir().unwrap();
        let destination = scratch.path().join("file");
        std::fs::write(&destination, b"old").unwrap();
        assert!(install_host_symlink("invalid\0target", &destination).is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 1);
    }
}
