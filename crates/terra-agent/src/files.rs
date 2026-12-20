//! The agent's file copy service (`AgentService::Files`): one file into or out of the box per
//! connection, as the workload's user unless the host asks for root.

use crate::workload::GuestUser;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt as _;
use terra_protocol::{
    FileReply, FileRequest, MAX_FILE_ERROR_BYTES, MAX_TRANSFER_FILE_BYTES, encode_frame, read_frame,
};
use tokio_util::sync::CancellationToken;

const COPY_CHUNK_BYTES: usize = 64 << 10;

/// Serves the one request on `conn` on a thread of its own, because that thread takes the copying
/// user's file access for good. The receiver resolves when the thread ends.
pub(crate) fn spawn(
    mut conn: File,
    workload_user: GuestUser,
    cancellation: CancellationToken,
) -> io::Result<tokio::sync::oneshot::Receiver<()>> {
    let (finished, ended) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("terra-files".into())
        .spawn(move || {
            let _ = serve(&mut conn, workload_user, &cancellation);
            let _ = finished.send(());
        })?;
    Ok(ended)
}

/// Why a request failed.
#[derive(Debug)]
enum Failure {
    /// Replied to as [`FileReply::Err`].
    Reply(io::Error),
    /// The file's raw bytes were under way or the connection broke, so no reply can follow.
    Stream(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Reply(error)
    }
}

fn serve(
    conn: &mut (impl Read + Write),
    workload_user: GuestUser,
    cancellation: &CancellationToken,
) -> io::Result<()> {
    let Some(request) = read_frame::<FileRequest>(conn)? else {
        return Ok(());
    };
    let (FileRequest::Put { as_root, .. } | FileRequest::Get { as_root, .. }) = request;
    let user = if as_root {
        GuestUser::Root
    } else {
        workload_user
    };
    let served = match user {
        GuestUser::Root => Ok(()),
        GuestUser::Workload => crate::workload::take_workload_file_access().map_err(Failure::Reply),
    }
    .and_then(|()| match request {
        FileRequest::Put {
            path,
            name,
            size,
            executable,
            ..
        } => put(conn, &path, &name, size, executable, cancellation),
        FileRequest::Get { path, .. } => get(conn, &path, cancellation),
    });
    match served {
        Ok(()) => send_reply(conn, &FileReply::Done),
        Err(Failure::Reply(error)) => send_reply(conn, &error_reply(&error, user)),
        Err(Failure::Stream(error)) => Err(error),
    }
}

fn send_reply(conn: &mut impl Write, reply: &FileReply) -> io::Result<()> {
    conn.write_all(&encode_frame(reply)?)
}

fn error_reply(error: &io::Error, user: GuestUser) -> FileReply {
    const ROOT_HINT: &str = "; --root copies as root";
    let mut reason = error.to_string();
    if error.kind() == io::ErrorKind::PermissionDenied && matches!(user, GuestUser::Workload) {
        reason.truncate(reason.floor_char_boundary(MAX_FILE_ERROR_BYTES - ROOT_HINT.len()));
        reason.push_str(ROOT_HINT);
    } else {
        reason.truncate(reason.floor_char_boundary(MAX_FILE_ERROR_BYTES));
    }
    FileReply::Err(reason)
}

/// What a name holds, never following a link there.
enum Entry {
    Missing,
    File,
    Link,
    Directory,
    Special,
}

fn entry_at(directory: impl AsFd, name: impl rustix::path::Arg) -> io::Result<Entry> {
    match rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Entry::File,
            FileType::Symlink => Entry::Link,
            FileType::Directory => Entry::Directory,
            _ => Entry::Special,
        }),
        Err(rustix::io::Errno::NOENT) => Ok(Entry::Missing),
        Err(error) => Err(error.into()),
    }
}

fn open_directory(path: &str) -> io::Result<File> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// The directory a `put` writes into and the entry's name in it: `name` inside `path` when `path`
/// is an existing directory, a link to one included, and `path` itself otherwise.
fn open_destination(path: &str, name: &str) -> io::Result<(File, OsString)> {
    match open_directory(path) {
        Ok(directory) => return Ok((directory, name.into())),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            if path.ends_with('/') {
                return Err(io::Error::new(
                    error.kind(),
                    format!("the destination is not an existing directory ({error})"),
                ));
            }
        }
        Err(error) => return Err(error),
    }
    let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
    let directory =
        open_directory(if parent.is_empty() { "/" } else { parent }).map_err(|error| {
            let suffix = if error.kind() == io::ErrorKind::NotFound {
                "; put creates no directories"
            } else {
                ""
            };
            io::Error::new(
                error.kind(),
                format!("the destination's directory cannot be opened ({error}){suffix}"),
            )
        })?;
    Ok((directory, leaf.into()))
}

fn put(
    conn: &mut (impl Read + Write),
    path: &str,
    name: &str,
    size: u64,
    executable: bool,
    cancellation: &CancellationToken,
) -> Result<(), Failure> {
    check_size_limit(size, "the file")?;
    let (directory, leaf) = open_destination(path, name)?;
    match entry_at(&directory, &leaf)? {
        Entry::Missing | Entry::File => {}
        Entry::Link => return Err(refusal("the destination is a link").into()),
        Entry::Directory => return Err(refusal("the destination is a directory").into()),
        Entry::Special => return Err(refusal("the destination is a special file").into()),
    }
    let (staged, mut file) =
        StagedFile::create(directory, leaf, terra_protocol::copy_mode(executable))?;
    send_reply(conn, &FileReply::Accepted).map_err(Failure::Stream)?;
    receive_exactly(conn, &mut file, size, cancellation)?;
    file.sync_all()?;
    if cancellation.is_cancelled() {
        return Err(Failure::Stream(cancelled()));
    }
    staged.commit()?;
    Ok(())
}

fn check_size_limit(size: u64, what: &str) -> io::Result<()> {
    if size > MAX_TRANSFER_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{what} is larger than the {} GiB limit",
                MAX_TRANSFER_FILE_BYTES >> 30
            ),
        ));
    }
    Ok(())
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the copy was cancelled")
}

fn refusal(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what}, which is not supported: only regular files are copied"),
    )
}

/// Writes exactly `size` bytes from `conn` into `file`. After a failed write the rest is still
/// read and dropped: the host sends every byte before it reads the reason.
fn receive_exactly(
    conn: &mut impl Read,
    file: &mut impl Write,
    size: u64,
    cancellation: &CancellationToken,
) -> Result<(), Failure> {
    let mut written = Ok(());
    copy_exactly(conn, size, cancellation, |chunk| {
        if written.is_ok() {
            written = file.write_all(chunk);
        }
        Ok(())
    })
    .map_err(Failure::Stream)?;
    written.map_err(Failure::Reply)
}

fn get(conn: &mut impl Write, path: &str, cancellation: &CancellationToken) -> Result<(), Failure> {
    match entry_at(rustix::fs::CWD, path)? {
        Entry::File => {}
        Entry::Missing => {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "the source does not exist").into(),
            );
        }
        Entry::Link => return Err(refusal("the source is a link").into()),
        Entry::Directory => return Err(refusal("the source is a directory").into()),
        Entry::Special => return Err(refusal("the source is a special file").into()),
    }
    let mut file = File::from(
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(io::Error::other("the source changed while it was opened").into());
    }
    check_size_limit(before.len(), "the source")?;
    send_reply(
        conn,
        &FileReply::Sending {
            size: before.len(),
            executable: terra_protocol::is_executable(before.mode()),
        },
    )
    .map_err(Failure::Stream)?;
    copy_exactly(&mut file, before.len(), cancellation, |chunk| {
        conn.write_all(chunk)
    })
    .map_err(Failure::Stream)?;
    let after = file.metadata()?;
    if (after.len(), after.mtime(), after.mtime_nsec())
        != (before.len(), before.mtime(), before.mtime_nsec())
    {
        return Err(io::Error::other(
            "the source changed while it was copied; retry once it is quiet",
        )
        .into());
    }
    Ok(())
}

/// Hands exactly `size` bytes read from `from` to `sink`; `from` ending first is an error.
fn copy_exactly(
    from: &mut impl Read,
    size: u64,
    cancellation: &CancellationToken,
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = vec![0; COPY_CHUNK_BYTES];
    let mut remaining = size;
    while remaining > 0 {
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let want = usize::try_from(remaining).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = match from.read(&mut buffer[..want]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file ended before its announced size",
                ));
            }
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        sink(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

/// A file made under a temporary name beside its destination; dropping it uncommitted removes it.
struct StagedFile {
    directory: File,
    temporary: OsString,
    destination: OsString,
    is_committed: bool,
}

impl StagedFile {
    /// The kernel applies the agent's umask to `mode`.
    fn create(directory: File, destination: OsString, mode: u32) -> io::Result<(Self, File)> {
        let temporary = generate_random_temp_name()?;
        let file = rustix::fs::openat(
            &directory,
            &temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode),
        )?;
        let staged = Self {
            directory,
            temporary,
            destination,
            is_committed: false,
        };
        Ok((staged, file.into()))
    }

    /// Renames the file over the destination entry itself, never through a link there.
    fn commit(mut self) -> io::Result<()> {
        rustix::fs::renameat(
            &self.directory,
            &self.temporary,
            &self.directory,
            &self.destination,
        )?;
        self.is_committed = true;
        self.directory.sync_all()
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.is_committed {
            let _ = rustix::fs::unlinkat(&self.directory, &self.temporary, AtFlags::empty());
        }
    }
}

fn generate_random_temp_name() -> io::Result<OsString> {
    let mut random = [0u8; 16];
    rustix::rand::getrandom(&mut random, rustix::rand::GetRandomFlags::empty())?;
    Ok(OsString::from(format!(
        ".terra-put-{:032x}",
        u128::from_le_bytes(random)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    struct TestConn {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl TestConn {
        fn new(request: &FileRequest, body: &[u8]) -> Self {
            let mut input = encode_frame(request).unwrap();
            input.extend_from_slice(body);
            Self {
                input: std::io::Cursor::new(input),
                output: Vec::new(),
            }
        }

        /// The replies, with the raw bytes of a `Sending` reply in its place.
        fn replies(&self) -> (Vec<FileReply>, Vec<u8>) {
            let mut output = self.output.as_slice();
            let mut replies = Vec::new();
            let mut body = Vec::new();
            while let Some(reply) = read_frame::<FileReply>(&mut output).unwrap() {
                if let FileReply::Sending { size, .. } = reply {
                    let (bytes, rest) = output.split_at(usize::try_from(size).unwrap());
                    body = bytes.to_vec();
                    output = rest;
                }
                replies.push(reply);
            }
            (replies, body)
        }
    }

    impl Read for TestConn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for TestConn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn put_request(path: &Path, size: usize, executable: bool) -> FileRequest {
        FileRequest::Put {
            path: path.to_str().unwrap().into(),
            name: "named".into(),
            size: u64::try_from(size).unwrap(),
            executable,
            as_root: true,
        }
    }

    fn serve_request(request: &FileRequest, body: &[u8]) -> (Vec<FileReply>, Vec<u8>) {
        let mut conn = TestConn::new(request, body);
        serve(&mut conn, GuestUser::Workload, &CancellationToken::new()).unwrap();
        conn.replies()
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn names_in(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A put lands at the path it names, or under the host's name inside a directory there (a
    /// link to one included); it replaces a file in one rename, takes only the executable bit,
    /// and leaves no temporary file.
    #[test]
    fn a_put_lands_by_rename_at_its_path_or_inside_a_directory_there() {
        let scratch = crate::create_scratch_path("files", "put-placement");
        let directory = scratch.join("directory");
        std::fs::create_dir_all(&directory).unwrap();
        std::os::unix::fs::symlink(&directory, scratch.join("alias")).unwrap();
        std::fs::write(scratch.join("file"), b"old").unwrap();
        std::fs::set_permissions(
            scratch.join("file"),
            std::fs::Permissions::from_mode(0o4777),
        )
        .unwrap();

        for (path, executable, landed) in [
            (scratch.join("file"), false, scratch.join("file")),
            (scratch.join("new"), true, scratch.join("new")),
            (directory.clone(), true, directory.join("named")),
            (scratch.join("alias/"), false, directory.join("named")),
        ] {
            let (replies, _) = serve_request(&put_request(&path, 3, executable), b"new");
            assert_eq!(replies, [FileReply::Accepted, FileReply::Done], "{path:?}");
            assert_eq!(std::fs::read(&landed).unwrap(), b"new", "{path:?}");
            assert_eq!(mode_of(&landed), if executable { 0o755 } else { 0o644 });
        }
        assert_eq!(names_in(&scratch), ["alias", "directory", "file", "new"]);
        assert_eq!(names_in(&directory), ["named"]);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A link, directory or special file in place of the destination entry is refused before any
    /// byte is taken, and what it names stays untouched; a missing directory is never created.
    #[test]
    fn a_put_refuses_anything_but_a_file_at_the_destination_and_creates_no_directory() {
        let scratch = crate::create_scratch_path("files", "put-refusals");
        let outside = scratch.join("outside");
        std::fs::create_dir_all(scratch.join("directory/named")).unwrap();
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("link")).unwrap();
        std::os::unix::fs::symlink(scratch.join("missing"), scratch.join("dangling")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            scratch.join("fifo"),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();

        for (path, reason) in [
            (
                "link",
                "the destination is a link, which is not supported: only regular files are copied",
            ),
            (
                "dangling",
                "the destination is a link, which is not supported: only regular files are copied",
            ),
            (
                "fifo",
                "the destination is a special file, which is not supported: only regular files are copied",
            ),
            (
                "directory",
                "the destination is a directory, which is not supported: only regular files are copied",
            ),
        ] {
            let (replies, _) = serve_request(&put_request(&scratch.join(path), 3, false), b"new");
            assert_eq!(replies, [FileReply::Err(reason.into())], "{path}");
        }
        for path in ["missing/", "missing/file", "outside/"] {
            let (replies, _) = serve_request(&put_request(&scratch.join(path), 3, false), b"new");
            assert_matches!(replies.as_slice(), [FileReply::Err(_)], "{path}");
        }
        let (replies, _) = serve_request(
            &put_request(&scratch.join("outside/child"), 3, false),
            b"new",
        );
        assert_matches!(
            replies.as_slice(),
            [FileReply::Err(reason)] if !reason.contains("put creates no directories")
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        assert!(!scratch.join("missing").exists());
        assert_eq!(
            names_in(&scratch),
            ["dangling", "directory", "fifo", "link", "outside"]
        );
        let (replies, _) = serve_request(
            &FileRequest::Put {
                path: scratch.join("oversized").to_str().unwrap().into(),
                name: "named".into(),
                size: MAX_TRANSFER_FILE_BYTES + 1,
                executable: false,
                as_root: true,
            },
            b"",
        );
        assert_eq!(
            replies,
            [FileReply::Err(
                "the file is larger than the 16 GiB limit".into()
            )]
        );
        assert!(!scratch.join("oversized").exists());
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A directory spelled with a trailing `/` that fails for a reason other than missing or not
    /// being a directory reports that error instead of claiming it does not exist.
    #[test]
    fn a_put_to_an_unreadable_directory_reports_permission_denied() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let scratch = crate::create_scratch_path("files", "put-unreadable-dir");
        let directory = scratch.join("locked");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error =
            open_destination(&format!("{}/", directory.to_str().unwrap()), "named").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!error.to_string().contains("not an existing directory"));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A host that stops short ends the connection without a reply, and the destination keeps its
    /// old contents with no temporary file left.
    #[test]
    fn a_short_put_keeps_the_destination() {
        let scratch = crate::create_scratch_path("files", "put-short");
        std::fs::create_dir_all(&scratch).unwrap();
        let destination = scratch.join("file");
        std::fs::write(&destination, b"old").unwrap();
        let mut conn = TestConn::new(&put_request(&destination, 12, false), b"short");
        let error = serve(&mut conn, GuestUser::Root, &CancellationToken::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(conn.replies().0, [FileReply::Accepted]);
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        assert_eq!(names_in(&scratch), ["file"]);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A failed write still takes every announced byte, so the reason reaches a host that sends
    /// the whole file before it reads a reply.
    #[test]
    fn a_failed_write_drains_the_stream_before_the_reason() {
        let mut conn = std::io::Cursor::new(vec![7; 3 * COPY_CHUNK_BYTES]);
        let mut full = [0u8; 10];
        let failure = receive_exactly(
            &mut conn,
            &mut full.as_mut_slice(),
            u64::try_from(3 * COPY_CHUNK_BYTES).unwrap(),
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert_matches!(failure, Failure::Reply(error) if error.kind() == io::ErrorKind::WriteZero);
        assert_eq!(
            conn.position(),
            u64::try_from(3 * COPY_CHUNK_BYTES).unwrap()
        );
    }

    /// A get sends the file's size and executable bit, exactly that many bytes, then `Done`.
    #[test]
    fn a_get_sends_the_announced_bytes_then_done() {
        let scratch = crate::create_scratch_path("files", "get");
        std::fs::create_dir_all(&scratch).unwrap();
        let source = scratch.join("tool");
        std::fs::write(&source, b"#!/bin/sh\n").unwrap();
        for (mode, executable) in [(0o700, true), (0o640, false)] {
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(mode)).unwrap();
            let request = FileRequest::Get {
                path: source.to_str().unwrap().into(),
                as_root: true,
            };
            let (replies, body) = serve_request(&request, b"");
            assert_eq!(
                replies,
                [
                    FileReply::Sending {
                        size: 10,
                        executable
                    },
                    FileReply::Done
                ]
            );
            assert_eq!(body, b"#!/bin/sh\n");
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A get refuses a link, directory, special file or missing source, and a file past the limit,
    /// with a reason and no bytes.
    #[test]
    fn a_get_refuses_anything_but_a_file_within_the_limit() {
        let scratch = crate::create_scratch_path("files", "get-refusals");
        std::fs::create_dir_all(scratch.join("directory")).unwrap();
        std::fs::write(scratch.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(scratch.join("secret"), scratch.join("link")).unwrap();
        File::create(scratch.join("big"))
            .unwrap()
            .set_len(MAX_TRANSFER_FILE_BYTES + 1)
            .unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            scratch.join("fifo"),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        for (path, reason) in [
            (
                "link",
                "the source is a link, which is not supported: only regular files are copied",
            ),
            (
                "directory",
                "the source is a directory, which is not supported: only regular files are copied",
            ),
            (
                "fifo",
                "the source is a special file, which is not supported: only regular files are copied",
            ),
            ("missing", "the source does not exist"),
            ("big", "the source is larger than the 16 GiB limit"),
        ] {
            let request = FileRequest::Get {
                path: scratch.join(path).to_str().unwrap().into(),
                as_root: true,
            };
            assert_eq!(
                serve_request(&request, b""),
                (vec![FileReply::Err(reason.into())], Vec::new()),
                "{path}"
            );
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// Without `--root` the agent first takes the workload's identity; a refused change of
    /// identity is replied to and nothing is copied.
    #[test]
    fn a_request_without_root_copies_as_the_workload_user_or_not_at_all() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let scratch = crate::create_scratch_path("files", "workload-identity");
        std::fs::create_dir_all(&scratch).unwrap();
        let request = FileRequest::Put {
            path: scratch.join("file").to_str().unwrap().into(),
            name: "named".into(),
            size: 3,
            executable: false,
            as_root: false,
        };
        let (replies, _) = serve_request(&request, b"new");
        assert_matches!(
            replies.as_slice(),
            [FileReply::Err(reason)] if reason.starts_with("Operation not permitted")
        );
        assert_eq!(names_in(&scratch), [] as [String; 0]);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn a_permission_error_names_root_only_for_the_workload_user() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_matches!(
            error_reply(&denied, GuestUser::Workload),
            FileReply::Err(reason) if reason.ends_with("; --root copies as root")
        );
        assert_matches!(
            error_reply(&denied, GuestUser::Root),
            FileReply::Err(reason) if !reason.contains("--root")
        );
        let long = io::Error::other("é".repeat(MAX_FILE_ERROR_BYTES));
        assert_matches!(
            error_reply(&long, GuestUser::Root),
            FileReply::Err(reason) if reason.len() == MAX_FILE_ERROR_BYTES
        );
        let long_denied = io::Error::new(
            io::ErrorKind::PermissionDenied,
            "é".repeat(MAX_FILE_ERROR_BYTES),
        );
        assert_matches!(
            error_reply(&long_denied, GuestUser::Workload),
            FileReply::Err(reason)
                if reason.len() <= MAX_FILE_ERROR_BYTES
                    && reason.ends_with("; --root copies as root")
        );
    }

    #[test]
    fn random_temp_suffix_has_fixed_hex_shape() {
        let name = generate_random_temp_name().unwrap().into_string().unwrap();
        let suffix = name.strip_prefix(".terra-put-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
