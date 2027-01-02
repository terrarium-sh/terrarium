//! `terra <box> put` and `terra <box> get`: copy one regular file into or out of a running box.

use crate::cli::{CopyArgs, GetArgs, PutArgs};
use crate::recipe::resolve;
use crate::staging::{StagedFile, create_staging_file};
use crate::state::BoxRef;
use crate::sys;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use terra_protocol::{
    AgentService, FileReply, FileRequest, MAX_TRANSFER_FILE_BYTES, read_frame_async,
    write_frame_async,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(kani)]
mod proofs;

const STALL_TIMEOUT: Duration = Duration::from_mins(1);
const TRANSFER_TIMEOUT: Duration = Duration::from_hours(1);
const COPY_CHUNK_BYTES: usize = 64 << 10;

pub async fn run_put(args: &PutArgs, name: Option<&str>, project_dir: &Path) -> Result<ExitCode> {
    let destination = GuestPath::parse(&args.guest_path)?;
    let bx = &resolve::resolve_box(name, project_dir, resolve::Existence::MustExist)?;
    put(
        &args.host_file,
        &destination,
        args.copy.root,
        connect(bx, "put", &args.copy),
    )
    .await
    .with_context(|| {
        format!(
            "copying {} to {} in {bx}",
            args.host_file.display(),
            destination.printable
        )
    })?;
    Ok(ExitCode::SUCCESS)
}

pub async fn run_get(args: &GetArgs, name: Option<&str>, project_dir: &Path) -> Result<ExitCode> {
    let source = GuestPath::parse(&args.guest_path)?;
    let bx = &resolve::resolve_box(name, project_dir, resolve::Existence::MustExist)?;
    let interrupted = crate::process::interrupt_signal()?;
    let copied = tokio::select! {
        copied = get(&source, &args.host_path, args.copy.root, connect(bx, "get", &args.copy)) => copied,
        () = interrupted => Err(anyhow::anyhow!("interrupted; the destination is unchanged")),
    };
    copied.with_context(|| {
        format!(
            "copying {} in {bx} to {}",
            source.printable,
            args.host_path.display()
        )
    })?;
    Ok(ExitCode::SUCCESS)
}

/// The agent connection, made only when awaited: a copy checks its host side first.
async fn connect(
    bx: &BoxRef,
    verb: &str,
    copy: &CopyArgs,
) -> Result<terra_platform::local_socket::AsyncLocalStream> {
    crate::session::connect_to_running_agent(
        bx,
        verb,
        AgentService::Files,
        "file service",
        copy.agent.agent_timeout,
    )
    .await
}

/// A guest path as typed, and normalized.
struct GuestPath {
    /// The path as typed, escaped for messages.
    printable: String,
    normalized: String,
    /// A trailing `/`, or a last component of `.` or `..`.
    is_spelled_as_directory: bool,
}

impl GuestPath {
    fn parse(typed: &str) -> Result<Self> {
        let normalized = crate::recipe::normalize_guest_path(Path::new(typed))?
            .to_string_lossy()
            .into_owned();
        terra_protocol::validate_guest_path(&normalized).map_err(anyhow::Error::msg)?;
        Ok(Self {
            printable: crate::render::escape_printable(typed),
            normalized,
            is_spelled_as_directory: matches!(typed.rsplit('/').next(), Some("" | "." | "..")),
        })
    }

    /// The path a put names: a trailing `/` asks the agent for an existing directory.
    fn put_path(&self) -> Result<String> {
        let path = if self.is_spelled_as_directory && self.normalized != "/" {
            format!("{}/", self.normalized)
        } else {
            self.normalized.clone()
        };
        terra_protocol::validate_guest_path(&path).map_err(anyhow::Error::msg)?;
        Ok(path)
    }

    /// The name a get gives its copy inside a host directory.
    fn file_name(&self) -> Result<&str> {
        anyhow::ensure!(
            !self.is_spelled_as_directory,
            "{} names a directory; get copies one file",
            self.printable
        );
        Ok(self.normalized.rsplit('/').next().unwrap_or_default())
    }
}

/// What a host path holds, never following a link there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostEntry {
    Missing,
    File,
    Link,
    Directory,
    Special,
}

impl HostEntry {
    fn read(path: &Path) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                Ok(if file_type.is_symlink() {
                    Self::Link
                } else if file_type.is_dir() {
                    Self::Directory
                } else if file_type.is_file() {
                    Self::File
                } else {
                    Self::Special
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Why only a regular file is copied, for any other entry.
    fn refusal(self, path: &Path) -> Option<String> {
        let what = match self {
            Self::Missing | Self::File => return None,
            Self::Link => "a link",
            Self::Directory => "a directory",
            Self::Special => "a special file",
        };
        Some(format!(
            "{} is {what}, which is not supported: only regular files are copied",
            path.display()
        ))
    }
}

/// Copies the host file at `source` to `destination` in the box, opening the file without
/// following a link before the agent is reached.
async fn put<S: AsyncRead + AsyncWrite + Unpin>(
    source: &Path,
    destination: &GuestPath,
    as_root: bool,
    connect: impl Future<Output = Result<S>>,
) -> Result<()> {
    let guest_path = destination.put_path()?;
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| terra_protocol::validate_file_name(name).is_ok())
        .with_context(|| {
            format!(
                "{} has no file name the guest can take; name a file, not a directory",
                source.display()
            )
        })?;
    let entry = HostEntry::read(source)?;
    anyhow::ensure!(
        entry != HostEntry::Missing,
        "{} does not exist",
        source.display()
    );
    if let Some(refusal) = entry.refusal(source) {
        anyhow::bail!(refusal);
    }
    let mut file = sys::open_regular_file_for_read_no_follow(source)
        .with_context(|| format!("opening {}", source.display()))?;
    let before = file.metadata()?;
    anyhow::ensure!(
        before.len() <= MAX_TRANSFER_FILE_BYTES,
        "{} is larger than the {} GiB limit",
        source.display(),
        MAX_TRANSFER_FILE_BYTES >> 30
    );
    let mut stream = connect.await?;
    send_request(
        &mut stream,
        &FileRequest::Put {
            path: guest_path,
            name: name.to_owned(),
            size: before.len(),
            executable: sys::is_executable(&before),
            as_root,
        },
    )
    .await?;
    check_accepted(read_reply(&mut stream).await?)?;
    send_exactly(&mut stream, &mut file, &before).await?;
    check_done(read_reply(&mut stream).await?)?;
    Ok(())
}

/// The entry a get writes: `name` inside `typed` when that is an existing directory, a link to
/// one included, and `typed` itself otherwise. It must be missing or a regular file, in an
/// existing directory. Whether the host can store the name is for its filesystem to say when the
/// entry is read.
fn place_download(typed: &Path, name: &str) -> Result<PathBuf> {
    let entry = if std::fs::metadata(typed).is_ok_and(|metadata| metadata.is_dir()) {
        anyhow::ensure!(
            is_one_component(name),
            "{} is not one plain file name; give the copy's full host path",
            crate::render::escape_printable(name)
        );
        typed.join(name)
    } else {
        anyhow::ensure!(
            !is_spelled_as_directory(typed),
            "{} is not an existing directory",
            typed.display()
        );
        typed.to_owned()
    };
    let kind = HostEntry::read(&entry)?;
    if let Some(refusal) = kind.refusal(&entry) {
        anyhow::bail!(refusal);
    }
    if kind == HostEntry::Missing {
        let parent = entry
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        anyhow::ensure!(
            std::fs::metadata(parent).is_ok_and(|metadata| metadata.is_dir()),
            "{} is not an existing directory; get creates no directories",
            parent.display()
        );
    }
    Ok(entry)
}

/// Enforced identically on every host so Windows drive prefixes, alternate data streams (`:`),
/// and backslash separators are refused everywhere instead of behind `cfg!(windows)`.
fn is_one_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

/// A trailing separator, or a last component of `.` or `..`.
fn is_spelled_as_directory(typed: &Path) -> bool {
    let bytes = typed.as_os_str().as_encoded_bytes();
    let last = bytes
        .rsplit(|byte| std::path::is_separator(char::from(*byte)))
        .next()
        .unwrap_or_default();
    matches!(last, b"" | b"." | b"..")
}

/// Copies `source` in the box to `destination` on the host. The copy is written beside its
/// destination and renamed over the entry only once every announced byte and the guest's `Done`
/// have arrived.
async fn get<S: AsyncRead + AsyncWrite + Unpin>(
    source: &GuestPath,
    destination: &Path,
    as_root: bool,
    connect: impl Future<Output = Result<S>>,
) -> Result<()> {
    let entry = place_download(destination, source.file_name()?)?;
    let mut copy = create_staging_file(&entry)?;
    let mut stream = connect.await?;
    send_request(
        &mut stream,
        &FileRequest::Get {
            path: source.normalized.clone(),
            as_root,
        },
    )
    .await?;
    let announced = check_sending(read_reply(&mut stream).await?)?;
    receive_exactly(&mut stream, copy.as_file_mut(), announced.size).await?;
    check_done(read_reply(&mut stream).await?)?;
    sys::set_open_file_mode(
        copy.as_file_mut(),
        terra_protocol::copy_mode(announced.executable) & !sys::person_umask(),
    )
    .with_context(|| format!("setting the mode of {}", entry.display()))?;
    StagedFile::finish(copy, &entry)?.commit()
}

/// A file the guest is about to send: exactly `size` raw bytes follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Announced {
    size: u64,
    executable: bool,
}

/// Why a reply ends a copy.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Guest(String),
    PastTheLimit(u64),
    OutOfTurn(&'static str),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Guest(reason) => {
                write!(
                    formatter,
                    "guest: {}",
                    crate::render::escape_printable(reason)
                )
            }
            Self::PastTheLimit(size) => write!(
                formatter,
                "the guest announced {size} bytes, past the {} GiB limit",
                MAX_TRANSFER_FILE_BYTES >> 30
            ),
            Self::OutOfTurn(reply) => write!(formatter, "the guest replied {reply} out of turn"),
        }
    }
}

impl std::error::Error for Refusal {}

fn out_of_turn(reply: FileReply) -> Refusal {
    match reply {
        FileReply::Err(reason) => Refusal::Guest(reason),
        FileReply::Accepted => Refusal::OutOfTurn("Accepted"),
        FileReply::Sending { .. } => Refusal::OutOfTurn("Sending"),
        FileReply::Done => Refusal::OutOfTurn("Done"),
    }
}

fn check_accepted(reply: FileReply) -> Result<(), Refusal> {
    match reply {
        FileReply::Accepted => Ok(()),
        other => Err(out_of_turn(other)),
    }
}

fn check_sending(reply: FileReply) -> Result<Announced, Refusal> {
    match reply {
        FileReply::Sending { size, executable } if size <= MAX_TRANSFER_FILE_BYTES => {
            Ok(Announced { size, executable })
        }
        FileReply::Sending { size, .. } => Err(Refusal::PastTheLimit(size)),
        other => Err(out_of_turn(other)),
    }
}

fn check_done(reply: FileReply) -> Result<(), Refusal> {
    match reply {
        FileReply::Done => Ok(()),
        other => Err(out_of_turn(other)),
    }
}

/// The raw bytes a copy still owes after its announced size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Remaining(u64);

impl Remaining {
    /// How much of a buffer of `capacity` bytes the next read may fill; `None` once nothing is
    /// owed.
    fn next_read_len(self, capacity: usize) -> Option<usize> {
        (self.0 > 0).then(|| usize::try_from(self.0).map_or(capacity, |owed| owed.min(capacity)))
    }

    /// Counts `received` bytes, refusing none, which is a stream that ended early, or more than is
    /// owed.
    #[must_use]
    fn take(&mut self, received: usize) -> bool {
        match self.0.checked_sub(received as u64) {
            Some(left) if received > 0 => {
                self.0 = left;
                true
            }
            _ => false,
        }
    }
}

async fn send_request(stream: &mut (impl AsyncWrite + Unpin), request: &FileRequest) -> Result<()> {
    tokio::time::timeout(STALL_TIMEOUT, write_frame_async(stream, request))
        .await
        .context("waiting to send the request")?
        .context("sending the request")
}

async fn read_reply(stream: &mut (impl AsyncRead + Unpin)) -> Result<FileReply> {
    tokio::time::timeout(STALL_TIMEOUT, read_frame_async(stream))
        .await
        .context("waiting for the guest's reply")?
        .context("reading the guest's reply")?
        .context("the guest closed the connection without replying")
}

/// Sends exactly the source's size in bytes, the size `before` holds.
async fn send_exactly(
    stream: &mut (impl AsyncWrite + Unpin),
    file: &mut File,
    before: &std::fs::Metadata,
) -> Result<()> {
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let mut buffer = vec![0; COPY_CHUNK_BYTES];
    let mut remaining = Remaining(before.len());
    while let Some(want) = remaining.next_read_len(buffer.len()) {
        anyhow::ensure!(Instant::now() < deadline, "the copy ran past one hour");
        let read = match file.read(&mut buffer[..want]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read.context("reading the source")?,
        };
        anyhow::ensure!(
            remaining.take(read),
            "the source shrank while it was copied"
        );
        if remaining == Remaining(0) {
            // The agent installs the file once its last byte arrives, so a changed source must
            // end the stream short of it.
            let after = file.metadata()?;
            anyhow::ensure!(
                after.len() == before.len() && after.modified()? == before.modified()?,
                "the source changed while it was copied; retry once it is quiet"
            );
        }
        tokio::time::timeout(STALL_TIMEOUT, stream.write_all(&buffer[..read]))
            .await
            .context("waiting to send file data")?
            .context("sending file data")?;
    }
    Ok(())
}

/// Writes exactly `size` raw bytes from the guest into `file`.
async fn receive_exactly(
    stream: &mut (impl AsyncRead + Unpin),
    file: &mut File,
    size: u64,
) -> Result<()> {
    use std::io::Write as _;
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let mut buffer = vec![0; COPY_CHUNK_BYTES];
    let mut remaining = Remaining(size);
    while let Some(want) = remaining.next_read_len(buffer.len()) {
        anyhow::ensure!(Instant::now() < deadline, "the copy ran past one hour");
        let read = tokio::time::timeout(STALL_TIMEOUT, stream.read(&mut buffer[..want]))
            .await
            .context("waiting for file data")?
            .context("receiving file data")?;
        anyhow::ensure!(
            remaining.take(read),
            "the guest stopped after {} of {size} bytes",
            size - remaining.0
        );
        file.write_all(&buffer[..read])
            .context("writing the copy")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
