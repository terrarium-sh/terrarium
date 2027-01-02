//! Host/guest messages, launch plans, and control-channel wire types.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod application;
mod bounded;
mod control;
pub mod dns;
mod files;
mod frames;
pub mod guest_image;
pub mod guest_root;
pub mod kernel_abi;
#[cfg(feature = "mux")]
pub mod mux;
pub mod network;
pub mod network_control;
#[cfg(feature = "packed-image")]
pub mod packed_image;
mod plan;
mod session;
pub mod socket;
pub mod vsock;

pub use control::{
    AGENT_HELLO, AGENT_PROTOCOL_VERSION, AgentCommand, AgentService, DEFAULT_STOP_GRACE_SECS,
    HostState, HostTime, LifecycleEvent, MAX_DIAGNOSTIC_EVENT_BYTES, STOP_SIGNAL,
};
pub use files::{
    FileReply, FileRequest, MAX_FILE_ERROR_BYTES, MAX_FILE_NAME_BYTES, MAX_GUEST_PATH_BYTES,
    MAX_TRANSFER_FILE_BYTES, copy_mode, is_executable, validate_file_name, validate_guest_path,
};
#[cfg(feature = "futures-io")]
pub use frames::read_frame_futures;
pub use frames::{
    Message, decode_frame, decode_frame_payload, encode_frame, frame_payload_len, read_frame,
};
#[cfg(feature = "tokio")]
pub use frames::{read_frame_async, write_frame_async};
pub use guest_root::{
    MAX_SUDO_COMMAND_BYTES, WORKLOAD_HOME, WORKLOAD_ID, WORKLOAD_USER_NAME, render_sudo_rule,
};
pub use plan::{
    KERNEL_CMDLINE, MAX_PLAN_BYTES, MAX_PUBLISHED_PORTS, Net, Plan, PlanMode, RESIZE2FS_GUEST_PATH,
    ROOT_DEVICE, RootfsMount, Share, VolumeMount, to_volume_device,
};
pub use session::{
    AgentOutput, ClientInput, DetachOutcome, ExecRequest, MAX_TERMINAL_CHUNK_BYTES, SessionClient,
    SessionControlReply, SessionControlRequest, TermSize,
};

#[cfg(test)]
mod tests {
    /// The types of the `impl Message for` and `impl Frame for` blocks at the top of `source`, each
    /// header read up to its `{` even when rustfmt breaks it across lines.
    fn message_types(source: &str) -> Vec<String> {
        let mut types = Vec::new();
        let mut lines = source.lines();
        while let Some(line) = lines.next() {
            if !line.starts_with("impl") {
                continue;
            }
            let mut header = line.to_owned();
            while !header.contains('{') {
                let Some(next) = lines.next() else { break };
                header.push(' ');
                header.push_str(next);
            }
            let header = header.split_whitespace().collect::<Vec<_>>().join(" ");
            if let Some((head, rest)) = header
                .split_once("Message for ")
                .or_else(|| header.split_once("Frame<'a> for "))
                && head.ends_with([' ', ':'])
            {
                let (ty, _) = rest.split_once(" where ").unwrap_or((rest, ""));
                types.push(ty.trim_end_matches('{').trim_end().to_owned());
            }
        }
        types
    }

    fn rust_sources(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(rust_sources(&path));
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
        files
    }

    /// The gate of the frame message `message`, or `None` for a message only the guest or the VM
    /// worker decodes. Panics for a message nobody has classified.
    fn message_gate(message: &str) -> Option<&'static str> {
        match message {
            "Open" => Some("message:network/Open"),
            "GuestFrame<&'a [u8]>" => Some("message:network/GuestFrame"),
            "AgentOutput" => Some("message:session/AgentOutput"),
            "SessionControlReply" => Some("message:session/SessionControlReply"),
            "FileReply" => Some("message:files/FileReply"),
            // The VM worker decodes the network process's replies.
            "Result<Resolved, Error>"
            | "Result<(), Error>"
            | "TcpEvent"
            | "HostFrame<&'a [u8]>"
            // The guest agent decodes what the host sends it.
            | "ClientInput"
            | "SessionControlRequest"
            | "ExecRequest"
            | "FileRequest"
            | "AgentService"
            | "AgentCommand"
            | "HostState"
            | "Plan"
            // The guest agent and the VM worker's components exchange these inside the worker.
            | "DnsQuery"
            | "FrontendControl"
            | "Publication"
            | "LifecycleEvent"
            // The supervisor reads the network process's startup report before the VM runs.
            | "Ready" => None,
            other => panic!("classify who decodes the frame message `{other}`"),
        }
    }

    /// Every type the frame codecs decode (each `impl Message` or `impl Frame` in a crate's sources) is
    /// classified: a gate in `scripts/checks/boundary-gates.json` when a host process outside the
    /// VM worker decodes it from bytes the guest or the worker controls, otherwise named in
    /// `message_gate` with who decodes it. A new message type fails here until it is classified,
    /// and the record names no other gate of these protocols.
    #[test]
    fn every_decoded_message_is_a_recorded_boundary_gate() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut messages = std::collections::BTreeSet::new();
        for krate in std::fs::read_dir(crates).unwrap() {
            let sources = krate.unwrap().path().join("src");
            if sources.is_dir() {
                for file in rust_sources(&sources) {
                    messages.extend(message_types(&std::fs::read_to_string(file).unwrap()));
                }
            }
        }
        assert!(messages.contains("Open") && messages.contains("Ready"));
        let gates: std::collections::BTreeSet<_> = messages
            .iter()
            .filter_map(|message| message_gate(message))
            .collect();
        let record: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(include_str!("../../../scripts/checks/boundary-gates.json"))
                .unwrap();
        let recorded = record
            .keys()
            .map(String::as_str)
            .filter(|key| {
                ["message:files/", "message:network/", "message:session/"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
            })
            .collect();
        assert_eq!(gates, recorded);
    }
}
