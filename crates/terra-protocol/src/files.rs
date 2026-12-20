//! Wire types for copying one file into or out of a running box (`AgentService::Files`).

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

/// The largest file one `put` or `get` copies.
pub const MAX_TRANSFER_FILE_BYTES: u64 = 16 << 30;
/// Linux's `PATH_MAX`.
pub const MAX_GUEST_PATH_BYTES: usize = 4096;
/// Linux's `NAME_MAX`.
pub const MAX_FILE_NAME_BYTES: usize = 255;
/// The agent shortens a longer reason to fit one [`FileReply::Err`].
pub const MAX_FILE_ERROR_BYTES: usize = 1024;

/// The one request on an [`crate::AgentService::Files`] connection. `as_root` is the `--root`
/// flag; without it the agent copies as the workload's user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileRequest {
    /// `size` raw bytes follow [`FileReply::Accepted`]. They become `path`, or `name` inside
    /// `path` when that is an existing directory; a `path` ending in `/` must be one.
    Put {
        #[serde(deserialize_with = "deserialize_guest_path")]
        path: String,
        #[serde(deserialize_with = "deserialize_file_name")]
        name: String,
        size: u64,
        executable: bool,
        as_root: bool,
    },
    Get {
        #[serde(deserialize_with = "deserialize_guest_path")]
        path: String,
        as_root: bool,
    },
}

impl crate::Message for FileRequest {
    /// The longest path and name, their length varints and the fixed fields.
    const MAX_PAYLOAD_BYTES: usize = MAX_GUEST_PATH_BYTES + MAX_FILE_NAME_BYTES + 32;
}

/// The agent's replies on an [`crate::AgentService::Files`] connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileReply {
    /// The agent takes the `put`'s bytes next.
    Accepted,
    /// Exactly `size` raw bytes of the `get`'s file follow.
    Sending {
        size: u64,
        executable: bool,
    },
    /// The file is complete in place.
    Done,
    Err(String),
}

impl crate::Message for FileReply {
    const MAX_PAYLOAD_BYTES: usize =
        MAX_FILE_ERROR_BYTES + crate::frames::BYTE_VARIANT_OVERHEAD_BYTES;
}

/// The mode a copy gets where modes are kept: only the executable bit travels.
#[must_use]
pub const fn copy_mode(is_executable: bool) -> u32 {
    if is_executable { 0o755 } else { 0o644 }
}

/// Whether a file with permission bits `mode` is sent as executable: any execute bit counts.
#[must_use]
pub const fn is_executable(mode: u32) -> bool {
    mode & 0o111 != 0
}

/// Refuses a guest path a [`FileRequest`] cannot carry.
pub fn validate_guest_path(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') {
        return Err("guest path must be absolute");
    }
    if path.len() > MAX_GUEST_PATH_BYTES {
        return Err("guest path is longer than 4096 bytes");
    }
    if path.contains('\0') {
        return Err("guest path contains a NUL");
    }
    Ok(())
}

/// Refuses a name that is not exactly one guest path component.
pub fn validate_file_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err("file name must be one path component");
    }
    if name.len() > MAX_FILE_NAME_BYTES {
        return Err("file name is longer than 255 bytes");
    }
    Ok(())
}

fn deserialize_guest_path<'de, D: Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let path = String::deserialize(decoder)?;
    validate_guest_path(&path).map_err(D::Error::custom)?;
    Ok(path)
}

fn deserialize_file_name<'de, D: Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let name = String::deserialize(decoder)?;
    validate_file_name(&name).map_err(D::Error::custom)?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_frame, read_frame};

    fn put(path: &str, name: &str) -> FileRequest {
        FileRequest::Put {
            path: path.into(),
            name: name.into(),
            size: u64::MAX,
            executable: true,
            as_root: true,
        }
    }

    #[test]
    fn the_largest_messages_fit_their_limits() {
        let path = format!("/{}", "p".repeat(MAX_GUEST_PATH_BYTES - 1));
        for request in [
            put(&path, &"n".repeat(MAX_FILE_NAME_BYTES)),
            FileRequest::Get {
                path,
                as_root: true,
            },
        ] {
            let frame = encode_frame(&request).unwrap();
            assert_eq!(read_frame(&mut frame.as_slice()).unwrap(), Some(request));
        }
        for reply in [
            FileReply::Accepted,
            FileReply::Sending {
                size: u64::MAX,
                executable: true,
            },
            FileReply::Done,
            FileReply::Err("e".repeat(MAX_FILE_ERROR_BYTES)),
        ] {
            let frame = encode_frame(&reply).unwrap();
            assert_eq!(read_frame(&mut frame.as_slice()).unwrap(), Some(reply));
        }
    }

    /// The agent decodes requests from the host, so every path it acts on is absolute and every
    /// name is one component: neither can climb out of the directory it names.
    #[test]
    fn requests_refuse_relative_paths_and_names_that_are_not_one_component() {
        let long_path = format!("/{}", "p".repeat(MAX_GUEST_PATH_BYTES));
        for (path, name) in [
            ("relative", "file"),
            ("", "file"),
            ("/nul\0", "file"),
            (long_path.as_str(), "file"),
            ("/tmp", ""),
            ("/tmp", "."),
            ("/tmp", ".."),
            ("/tmp", "a/b"),
            ("/tmp", "nul\0"),
        ] {
            let frame = crate::frames::frame_bytes(&put(path, name));
            let error = read_frame::<FileRequest>(&mut frame.as_slice()).unwrap_err();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidData,
                "{path:?} {name:?}"
            );
        }
        let long_name = "n".repeat(MAX_FILE_NAME_BYTES + 1);
        let frame = crate::frames::frame_bytes(&put("/tmp", &long_name));
        assert!(read_frame::<FileRequest>(&mut frame.as_slice()).is_err());
        for name in ["file", "..file", "a\\b", "名前"] {
            let frame = encode_frame(&put("/", name)).unwrap();
            assert!(
                read_frame::<FileRequest>(&mut frame.as_slice()).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn file_messages_retain_their_wire_format() {
        assert_eq!(&encode_frame(&FileReply::Accepted).unwrap()[4..], &[0]);
        assert_eq!(
            &encode_frame(&FileReply::Sending {
                size: 300,
                executable: true
            })
            .unwrap()[4..],
            &[1, 0xac, 0x02, 1]
        );
        assert_eq!(&encode_frame(&FileReply::Done).unwrap()[4..], &[2]);
        assert_eq!(
            &encode_frame(&FileRequest::Get {
                path: "/a".into(),
                as_root: false
            })
            .unwrap()[4..],
            &[1, 2, b'/', b'a', 0]
        );
    }
}
