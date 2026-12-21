//! Guard that the share pool and device glue reach host files only through `ShareHandle`.

/// The share pool and WIT glue sit outside the `share` module, so the compiler lets them reach
/// host files only through `ShareHandle`; the block host reaches disks only through its
/// `DiskGrant`. This refuses the names of the other ways to a host file: ambient file, process,
/// environment and network APIs, foreign functions, included source, paths, raw descriptors,
/// terra's local sockets, WASI or cap-std preopens, minting a share root or a file disk (whose
/// openers take a `&str` path without naming `Path`) and terra-platform's path helpers. Any of
/// them would bypass the proved boundary; a denylist cannot prove there is no other.
#[test]
fn confined_files_open_no_host_file_themselves() {
    const AMBIENT_WORDS: [&str; 16] = [
        "fs",
        "File",
        "OpenOptions",
        "os",
        "process",
        "env",
        "net",
        "rustix",
        "libc",
        "windows_sys",
        "uds_windows",
        "extern",
        "include",
        "Path",
        "PathBuf",
        "nix",
    ];
    const AMBIENT_FRAGMENTS: [&str; 11] = [
        "share_root",
        "ShareGrant::new",
        "DiskHandle",
        "FileDisk",
        "LocalStream",
        "from_raw",
        "open_regular_file",
        "set_owner_only",
        "ambient",
        "WasiCtxBuilder",
        "preopened_dir",
    ];
    let consumers = [
        ("bindings.rs", include_str!("bindings.rs")),
        ("host.rs", include_str!("host.rs")),
        ("block/host.rs", include_str!("../block/host.rs")),
        ("share.rs", include_str!("../share.rs")),
        (
            "share_pool.rs",
            include_str!("../../../../terra-platform/src/filesystem/share_pool.rs"),
        ),
    ];
    for (file, source) in consumers {
        for code in source
            .lines()
            .map(|line| line.split("//").next().unwrap_or_default())
        {
            for word in code.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
                assert!(!AMBIENT_WORDS.contains(&word), "{file} names {word}");
            }
            for fragment in AMBIENT_FRAGMENTS {
                assert!(!code.contains(fragment), "{file} names {fragment}");
            }
        }
    }
}
