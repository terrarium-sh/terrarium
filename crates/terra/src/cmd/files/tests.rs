use super::*;
use terra_protocol::encode_frame;
use tokio::io::DuplexStream;

fn guest_path(typed: &str) -> GuestPath {
    GuestPath::parse(typed).unwrap()
}

fn frame(reply: &FileReply) -> Vec<u8> {
    encode_frame(reply).unwrap()
}

fn names_in(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A connection that fails the test when a copy awaits it.
fn unreachable_guest() -> impl Future<Output = Result<DuplexStream>> {
    std::future::poll_fn(|_| panic!("the guest was reached before the host side was checked"))
}

/// A guest that reads one request, answers with `script` (frames and raw bytes alike) and hangs
/// up; its task returns the request.
fn scripted_guest(
    script: Vec<u8>,
) -> (
    impl Future<Output = Result<DuplexStream>>,
    tokio::task::JoinHandle<FileRequest>,
) {
    let (host, mut guest) = tokio::io::duplex(1 << 20);
    let served = tokio::spawn(async move {
        let request = read_frame_async::<FileRequest>(&mut guest)
            .await
            .unwrap()
            .unwrap();
        guest.write_all(&script).await.unwrap();
        request
    });
    (async { Ok(host) }, served)
}

/// A guest that accepts one put and returns its request and the raw bytes that followed it.
fn accepting_guest() -> (
    impl Future<Output = Result<DuplexStream>>,
    tokio::task::JoinHandle<(FileRequest, Vec<u8>)>,
) {
    let (host, mut guest) = tokio::io::duplex(1 << 16);
    let served = tokio::spawn(async move {
        let request = read_frame_async::<FileRequest>(&mut guest)
            .await
            .unwrap()
            .unwrap();
        let FileRequest::Put { size, .. } = request else {
            panic!("expected a put, got {request:?}")
        };
        write_frame_async(&mut guest, &FileReply::Accepted)
            .await
            .unwrap();
        let mut body = vec![0; usize::try_from(size).unwrap()];
        guest.read_exact(&mut body).await.unwrap();
        write_frame_async(&mut guest, &FileReply::Done)
            .await
            .unwrap();
        (request, body)
    });
    (async { Ok(host) }, served)
}

/// Only a trailing `/` survives normalization, as the agent's cue for an existing directory, and
/// a get names its copy after the typed path's last component.
#[test]
fn guest_paths_keep_only_a_trailing_slash_of_how_they_were_typed() {
    for (typed, put_path, name) in [
        ("/srv/file", "/srv/file", Some("file")),
        ("/srv//./file", "/srv/file", Some("file")),
        ("/srv/x/../file", "/srv/file", Some("file")),
        ("/srv/", "/srv/", None),
        ("/srv/.", "/srv/", None),
        ("/srv/x/..", "/srv/", None),
        ("/", "/", None),
    ] {
        let path = guest_path(typed);
        assert_eq!(path.put_path().unwrap(), put_path, "{typed}");
        assert_eq!(path.file_name().ok(), name, "{typed}");
    }
    let at_limit = format!("/{}/", "p".repeat(terra_protocol::MAX_GUEST_PATH_BYTES - 1));
    assert!(guest_path(&at_limit).put_path().is_err());
    let too_long = format!("/{}", "p".repeat(terra_protocol::MAX_GUEST_PATH_BYTES));
    for typed in ["srv/file", "", "/nul\0", "/back\\slash", too_long.as_str()] {
        assert!(GuestPath::parse(typed).is_err(), "{typed:?}");
    }
}

#[test]
fn a_host_path_is_spelled_as_a_directory_by_its_last_component() {
    let separator = std::path::MAIN_SEPARATOR;
    for typed in [
        format!("out{separator}"),
        "out/".into(),
        ".".into(),
        "..".into(),
        format!("a{separator}."),
        format!("a{separator}.."),
    ] {
        assert!(is_spelled_as_directory(Path::new(&typed)), "{typed}");
    }
    for typed in ["out", "a/b", ".hidden", "a..", "..a"] {
        assert!(!is_spelled_as_directory(Path::new(typed)), "{typed}");
    }
}

/// A get lands inside an existing directory, a link to one included, under the guest file's
/// name, and otherwise at the path as typed. A path spelled as a directory must be one, and a
/// missing directory is never created.
#[test]
fn a_get_lands_inside_an_existing_directory_or_at_the_path_typed() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path();
    let directory = base.join("directory");
    std::fs::create_dir(&directory).unwrap();
    crate::sys::symlink_dir(&directory, base.join("alias")).unwrap();
    std::fs::write(base.join("file"), b"").unwrap();
    let separator = std::path::MAIN_SEPARATOR;
    for (typed, landed) in [
        (directory.clone(), directory.join("name")),
        (
            base.join(format!("directory{separator}")),
            directory.join("name"),
        ),
        (base.join("alias"), base.join("alias").join("name")),
        (base.join("file"), base.join("file")),
        (base.join("new"), base.join("new")),
    ] {
        assert_eq!(
            place_download(&typed, "name").unwrap(),
            landed,
            "{}",
            typed.display()
        );
    }
    for (typed, refusal) in [
        (
            format!("missing{separator}"),
            "is not an existing directory",
        ),
        (format!("file{separator}"), "is not an existing directory"),
        (
            format!("missing{separator}new"),
            "get creates no directories",
        ),
    ] {
        let error = place_download(&base.join(&typed), "name").unwrap_err();
        assert!(error.to_string().contains(refusal), "{typed}: {error:#}");
    }
    assert_eq!(names_in(base), ["alias", "directory", "file"]);
}

/// The guest file's name joins a host directory only as one plain path component on every host:
/// on Windows `c:x` would replace the directory, `foo:stream` would address an alternate data
/// stream, and `a\b` would descend into a subfolder. Whether the host can store the name is the
/// host filesystem's call, made when the entry is read before the guest is asked anything.
#[test]
fn a_get_names_its_copy_only_with_one_path_component() {
    let scratch = tempfile::tempdir().unwrap();
    let directory = scratch.path();
    assert_eq!(
        place_download(directory, "copy.txt").unwrap(),
        directory.join("copy.txt")
    );
    for name in ["", ".", "..", "a/b", r"a\b", "c:x", "foo:stream", "nul\0"] {
        let error = place_download(directory, name).unwrap_err();
        assert!(
            error.to_string().contains("is not one plain file name"),
            "{name:?}: {error:#}"
        );
    }
    let unstorable = place_download(directory, &"n".repeat(300)).unwrap_err();
    assert!(
        unstorable.to_string().starts_with("reading "),
        "{unstorable:#}"
    );
    assert_eq!(names_in(directory), [] as [String; 0]);
}

/// A link, directory or special file at the entry a get would write is refused, so a link there,
/// one the guest planted through a writable share included, is never written through, and what it
/// names stays as it was. Links above the entry resolve.
#[test]
fn a_get_refuses_anything_but_a_file_at_the_entry() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path();
    let outside = base.join("outside");
    std::fs::write(&outside, b"outside").unwrap();
    crate::sys::symlink_file(&outside, base.join("link")).unwrap();
    crate::sys::symlink_file(base.join("missing"), base.join("dangling")).unwrap();
    std::fs::create_dir_all(base.join("directory").join("name")).unwrap();
    #[cfg(unix)]
    let _socket = std::os::unix::net::UnixListener::bind(base.join("socket")).unwrap();
    let refused = [
        (base.join("link"), "a link"),
        (base.join("dangling"), "a link"),
        (base.join("directory"), "a directory"),
        #[cfg(unix)]
        (base.join("socket"), "a special file"),
    ];
    for (typed, what) in refused {
        let error = place_download(&typed, "name").unwrap_err();
        assert!(
            error.to_string().ends_with(&format!(
                " is {what}, which is not supported: only regular files are copied"
            )),
            "{error:#}"
        );
    }
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
}

/// A get replaces the destination with exactly the announced bytes and, where modes are kept,
/// only the executable bit, leaving no temporary file.
#[tokio::test]
async fn a_get_replaces_the_destination_with_the_announced_bytes() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("copy");
    std::fs::write(&destination, b"old").unwrap();
    for executable in [true, false] {
        let mut script = frame(&FileReply::Sending {
            size: 5,
            executable,
        });
        script.extend(b"fresh");
        script.extend(frame(&FileReply::Done));
        let (connect, served) = scripted_guest(script);
        get(&guest_path("/srv/file"), &destination, true, connect)
            .await
            .unwrap();
        assert_eq!(
            served.await.unwrap(),
            FileRequest::Get {
                path: "/srv/file".into(),
                as_root: true,
            }
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"fresh");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&destination).unwrap().permissions()
            ) & 0o7777,
            terra_protocol::copy_mode(executable)
        );
    }
    assert_eq!(names_in(scratch.path()), ["copy"]);
}

/// A guest that hands over its bytes one at a time gets exactly those bytes written: each read
/// writes what it returned, never the rest of the slice it was offered.
#[tokio::test]
async fn a_get_writes_only_the_bytes_each_read_returns() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("copy");
    let (host, mut guest) = tokio::io::duplex(1);
    let served = tokio::spawn(async move {
        read_frame_async::<FileRequest>(&mut guest)
            .await
            .unwrap()
            .unwrap();
        let mut script = frame(&FileReply::Sending {
            size: 6,
            executable: false,
        });
        script.extend(b"bytes!");
        script.extend(frame(&FileReply::Done));
        guest.write_all(&script).await.unwrap();
    });
    get(&guest_path("/srv/file"), &destination, false, async {
        Ok(host)
    })
    .await
    .unwrap();
    served.await.unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"bytes!");
}

/// A link the guest swaps into the destination after the host checked it is replaced by the
/// rename, not written through: the file it names keeps its contents.
#[cfg(unix)]
#[tokio::test]
async fn a_link_raced_into_the_destination_is_replaced_not_followed() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("copy");
    std::fs::write(&destination, b"old").unwrap();
    let outside = scratch.path().join("outside");
    std::fs::write(&outside, b"outside").unwrap();
    let (host, mut guest) = tokio::io::duplex(1 << 16);
    let (swapped, target) = (destination.clone(), outside.clone());
    let served = tokio::spawn(async move {
        read_frame_async::<FileRequest>(&mut guest)
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_file(&swapped).unwrap();
        std::os::unix::fs::symlink(&target, &swapped).unwrap();
        let mut script = frame(&FileReply::Sending {
            size: 3,
            executable: false,
        });
        script.extend(b"new");
        script.extend(frame(&FileReply::Done));
        guest.write_all(&script).await.unwrap();
    });
    get(&guest_path("/srv/file"), &destination, false, async {
        Ok(host)
    })
    .await
    .unwrap();
    served.await.unwrap();
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    assert!(std::fs::symlink_metadata(&destination).unwrap().is_file());
    assert_eq!(std::fs::read(&destination).unwrap(), b"new");
}

/// A guest error, a reply out of turn, a size past the limit, or a stream that ends short or runs
/// long leaves the destination as it was and no temporary file behind. The guest's reason prints
/// escaped on one line.
#[tokio::test]
async fn a_failed_get_leaves_the_destination_untouched() {
    let sending = |size| {
        frame(&FileReply::Sending {
            size,
            executable: false,
        })
    };
    let done = frame(&FileReply::Done);
    let cases = [
        (
            "guest error",
            frame(&FileReply::Err("gone\nterra: copied".into())),
            "guest: gone\\nterra: copied",
        ),
        (
            "out of turn",
            frame(&FileReply::Accepted),
            "the guest replied Accepted out of turn",
        ),
        (
            "past the limit",
            sending(MAX_TRANSFER_FILE_BYTES + 1),
            "past the 16 GiB limit",
        ),
        (
            "short",
            [sending(10), b"abc".to_vec()].concat(),
            "the guest stopped after 3 of 10 bytes",
        ),
        (
            "long",
            [sending(3), b"hello".to_vec(), done.clone()].concat(),
            "exceeds the",
        ),
        (
            "no done",
            [sending(3), b"new".to_vec()].concat(),
            "closed the connection without replying",
        ),
        (
            "done out of turn",
            [sending(3), b"new".to_vec(), frame(&FileReply::Accepted)].concat(),
            "the guest replied Accepted out of turn",
        ),
        (
            "error after the bytes",
            [
                sending(3),
                b"new".to_vec(),
                frame(&FileReply::Err("changed".into())),
            ]
            .concat(),
            "guest: changed",
        ),
    ];
    for (case, script, expected) in cases {
        let scratch = tempfile::tempdir().unwrap();
        let destination = scratch.path().join("copy");
        std::fs::write(&destination, b"old").unwrap();
        let (connect, _served) = scripted_guest(script);
        let error = get(&guest_path("/srv/file"), &destination, false, connect)
            .await
            .unwrap_err();
        let rendered = crate::render::render_error(&error);
        assert!(rendered.contains(expected), "{case}: {rendered}");
        assert!(!rendered.contains('\n'), "{case}: {rendered}");
        assert_eq!(std::fs::read(&destination).unwrap(), b"old", "{case}");
        assert_eq!(names_in(scratch.path()), ["copy"], "{case}");
    }
}

/// A get checks where it writes before the guest is reached: a refused destination never
/// contacts the guest, and neither does a guest path that names a directory.
#[tokio::test]
async fn a_refused_get_never_reaches_the_guest() {
    let scratch = tempfile::tempdir().unwrap();
    let link = scratch.path().join("link");
    crate::sys::symlink_file(scratch.path().join("target"), &link).unwrap();
    for (source, destination) in [
        ("/srv/file", link.clone()),
        ("/srv/", scratch.path().to_path_buf()),
        ("/srv/file", scratch.path().join("missing").join("copy")),
    ] {
        assert!(
            get(
                &guest_path(source),
                &destination,
                false,
                unreachable_guest()
            )
            .await
            .is_err()
        );
    }
    assert_eq!(names_in(scratch.path()), ["link"]);
}

/// A put sends the source's own name, size and executable bit and exactly its bytes; the guest
/// path keeps a trailing `/` and nothing else of how it was typed.
#[tokio::test]
async fn a_put_sends_the_file_as_announced() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("tool.sh");
    let payload: Vec<u8> = (0..=255).cycle().take(3 * COPY_CHUNK_BYTES + 7).collect();
    std::fs::write(&source, &payload).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&source, std::os::unix::fs::PermissionsExt::from_mode(0o710)).unwrap();
    let (connect, served) = accepting_guest();
    put(&source, &guest_path("/srv//bin/.."), false, connect)
        .await
        .unwrap();
    let (request, body) = served.await.unwrap();
    assert_eq!(
        request,
        FileRequest::Put {
            path: "/srv/".into(),
            name: "tool.sh".into(),
            size: payload.len() as u64,
            executable: cfg!(unix),
            as_root: false,
        }
    );
    assert_eq!(body, payload);
}

/// A link, directory, special file or missing source is refused without reaching the guest.
#[tokio::test]
async fn a_put_refuses_anything_but_a_file_before_the_guest_is_reached() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path();
    std::fs::write(base.join("secret"), b"private").unwrap();
    crate::sys::symlink_file(base.join("secret"), base.join("link")).unwrap();
    std::fs::create_dir(base.join("directory")).unwrap();
    #[cfg(unix)]
    let _socket = std::os::unix::net::UnixListener::bind(base.join("socket")).unwrap();
    let at_limit = format!("/{}/", "p".repeat(terra_protocol::MAX_GUEST_PATH_BYTES - 1));
    let source = base.join("valid");
    std::fs::write(&source, b"data").unwrap();
    let error = put(&source, &guest_path(&at_limit), false, unreachable_guest())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("longer than"), "{error:#}");
    let refused = [
        (base.join("link"), "is a link"),
        (base.join("directory"), "is a directory"),
        (base.join("missing"), "does not exist"),
        (base.join(".."), "has no file name"),
        #[cfg(unix)]
        (base.join("socket"), "is a special file"),
    ];
    for (source, expected) in refused {
        let error = put(&source, &guest_path("/tmp/"), false, unreachable_guest())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error:#}");
    }
}

/// The source is opened before the guest is reached. A guest that, once contacted, renames
/// another file over the source through a writable share cannot change which file is sent.
#[cfg(unix)]
#[tokio::test]
async fn the_source_is_opened_before_the_guest_is_reached() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    std::fs::write(&source, b"original").unwrap();
    let decoy = scratch.path().join("decoy");
    std::fs::write(&decoy, b"swapped!").unwrap();
    let (accepted, served) = accepting_guest();
    let renamed = source.clone();
    let connect = async move {
        std::fs::rename(&decoy, &renamed).unwrap();
        accepted.await
    };
    put(&source, &guest_path("/tmp/copy"), false, connect)
        .await
        .unwrap();
    assert_eq!(served.await.unwrap().1, b"original");
}

/// A source that grows or shrinks while it is sent fails the put before its last byte, so the
/// agent, which installs the copy once that byte arrives, never does.
#[tokio::test]
async fn a_source_that_changes_during_a_put_never_completes_the_stream() {
    let size = 2 * COPY_CHUNK_BYTES + 1;
    for (is_growing, refusal) in [
        (true, "the source changed while it was copied"),
        (false, "the source shrank while it was copied"),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        std::fs::write(&source, vec![1; size]).unwrap();
        let (host, mut guest) = tokio::io::duplex(1 << 16);
        let changed = source.clone();
        let served = tokio::spawn(async move {
            read_frame_async::<FileRequest>(&mut guest)
                .await
                .unwrap()
                .unwrap();
            if is_growing {
                let mut file = File::options().append(true).open(&changed).unwrap();
                std::io::Write::write_all(&mut file, b"more").unwrap();
            } else {
                File::options()
                    .write(true)
                    .open(&changed)
                    .unwrap()
                    .set_len(1)
                    .unwrap();
            }
            write_frame_async(&mut guest, &FileReply::Accepted)
                .await
                .unwrap();
            let mut received = Vec::new();
            guest.read_to_end(&mut received).await.unwrap();
            received.len()
        });
        let error = put(&source, &guest_path("/tmp/copy"), false, async { Ok(host) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains(refusal), "{error:#}");
        assert!(served.await.unwrap() < size);
    }
}

/// The guest's refusal of a put reaches the person escaped, on one line.
#[tokio::test]
async fn a_guest_refusal_of_a_put_prints_on_one_line() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    std::fs::write(&source, b"data").unwrap();
    let (connect, _served) = scripted_guest(frame(&FileReply::Err(
        "denied\r\nterra: done\x1b[2J".into(),
    )));
    let error = put(&source, &guest_path("/etc/copy"), false, connect)
        .await
        .unwrap_err();
    let rendered = crate::render::render_error(&error);
    assert!(!rendered.contains(['\n', '\r', '\x1b']), "{rendered}");
    assert!(rendered.contains("guest: denied"), "{rendered}");
}
