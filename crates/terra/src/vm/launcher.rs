//! Build the sandboxed VM launch and its grants.

use super::boot::{BootSpec, VM_PROCESS_FLAG_ARG};
use crate::state::{self, BoxRef};
use anyhow::{Context as _, Result, ensure};
use std::path::Path;
use std::process::Command;
use terra_runtime::component::AccessMode;
use terra_sandbox::{Access, Grant, Launch};

pub(super) fn prepare_vm_launch(
    spec: &BootSpec,
    bx: &BoxRef,
    exe: &Path,
) -> Result<terra_sandbox::PreparedLaunch> {
    let grants = build_sandbox_grants(spec, bx)?;
    let mut command = Command::new(exe);
    command.arg(VM_PROCESS_FLAG_ARG).arg(bx.get_dir());
    for name in ["RUST_LOG", "TERRA_BOOT_TRACE", "TERRA_ALLOW_ROOT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (index, mount) in spec.active_mounts().iter().enumerate() {
        let identity = granted_directory_identity(&grants, &mount.host)?;
        command.env(mount_id_env(index), identity.to_string());
    }
    terra_sandbox::prepare_launch(Launch {
        role: terra_sandbox::Role::Vm,
        command,
        grants,
        staging_directory: &crate::state::get_terra_home_path()?,
    })
}

/// The variable that hands the VM worker the identity of share `index`'s validated root.
pub(crate) fn mount_id_env(index: usize) -> String {
    format!("TERRA_MOUNT_ID_{index}")
}

fn granted_directory_identity(
    grants: &[Grant],
    path: &Path,
) -> Result<terra_platform::filesystem::share::FileId> {
    let directory = grants
        .iter()
        .find(|grant| grant.path == path)
        .and_then(|grant| grant.directory.as_ref())
        .with_context(|| format!("missing validated share root {}", path.display()))?;
    Ok(terra_platform::filesystem::share::file_identity(directory)?)
}

fn to_sandbox_access(mode: AccessMode) -> Access {
    match mode {
        AccessMode::ReadOnly => Access::ReadOnly,
        AccessMode::ReadWrite => Access::ReadWrite,
    }
}

fn build_sandbox_grants(spec: &BootSpec, bx: &BoxRef) -> Result<Vec<Grant>> {
    ensure!(
        bx.get_dir().is_absolute(),
        "the box state path must be absolute"
    );
    ensure!(
        bx.get_dir().is_dir(),
        "box state directory {} does not exist",
        bx.get_dir().display()
    );
    let mut grants = Vec::new();
    for share in spec.active_mounts() {
        let mut grant = Grant::new(&share.host, to_sandbox_access(share.mode.into()));
        grant.directory = Some(
            terra_platform::filesystem::share::open_share_root(&share.host)
                .with_context(|| format!("opening approved share {}", share.host.display()))?,
        );
        grants.push(grant);
    }
    // The box directory itself stays ungranted: it holds stale volumes the recipe no longer names
    // and entries the host CLI trusts, such as the setup stamp.
    grants.push(Grant::new(
        bx.get_dir().join(state::RUNTIME_LOG_DIR),
        Access::ReadWrite,
    ));
    for volume in &spec.recipe.volumes {
        grants.push(Grant::new(
            bx.get_volume_image_path(&volume.name),
            Access::ReadWrite,
        ));
    }
    grants.push(Grant::new(
        bx.get_dir().join(state::ROOTFS_FILE),
        to_sandbox_access(super::rootfs_access(spec)),
    ));
    for name in [
        state::RECIPE_FILE,
        state::PINNED_PATHS_FILE,
        state::ORIGIN_FILE,
        state::SETUP_STAMP,
        state::HOST_PID_FILE,
        state::SUPERVISOR_PID_FILE,
        state::PID_FILE,
    ] {
        let path = bx.get_dir().join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_file(),
                    "box metadata {} is not a regular file",
                    path.display()
                );
                grants.push(Grant::new(path, Access::ReadOnly));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(grants)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{Mount, MountMode, Recipe, Volume, VolumeLifetime};
    use terra_protocol::PlanMode;

    #[test]
    fn sandbox_grants_keep_metadata_readonly_and_exclude_workload_shares_during_setup() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let box_dir = base.join("box");
        let share = base.join("share");
        std::fs::create_dir_all(&box_dir).unwrap();
        std::fs::create_dir_all(&share).unwrap();
        let metadata = [
            state::RECIPE_FILE,
            state::HOST_PID_FILE,
            state::SUPERVISOR_PID_FILE,
        ]
        .map(|name| box_dir.join(name));
        for file in &metadata {
            std::fs::write(file, "{}").unwrap();
        }
        let bx = BoxRef::from_state_dir(box_dir, &base);
        std::fs::write(bx.get_volume_image_path("stale"), "").unwrap();
        let mut spec = spec(&base, terra_protocol::PlanMode::Run);
        spec.recipe.workload.mounts.push(Mount {
            host: share.clone(),
            guest: "/share".into(),
            mode: MountMode::ReadOnly,
        });
        spec.recipe.volumes.push(Volume {
            name: "scratch".into(),
            guest: Some("/scratch".into()),
            rootfs_overlay: false,
            size_mib: 8,
            lifetime: VolumeLifetime::Boot,
        });
        let grants = build_sandbox_grants(&spec, &bx).unwrap();
        assert!(grants.iter().any(|grant| {
            grant.path == share && grant.access == Access::ReadOnly && grant.directory.is_some()
        }));
        for file in &metadata {
            assert!(
                grants.iter().any(|grant| {
                    &grant.path == file
                        && grant.access == Access::ReadOnly
                        && grant.directory.is_none()
                }),
                "{}",
                file.display()
            );
        }
        assert!(grants.iter().any(|grant| {
            grant.path == bx.get_volume_image_path("scratch") && grant.access == Access::ReadWrite
        }));
        assert!(!grants.iter().any(|grant| {
            grant.path == bx.get_dir() || grant.path == bx.get_volume_image_path("stale")
        }));
        assert!(grants.iter().any(|grant| {
            grant.path == bx.get_dir().join(state::RUNTIME_LOG_DIR)
                && grant.access == Access::ReadWrite
        }));
        spec.mode = terra_protocol::PlanMode::Setup;
        let grants = build_sandbox_grants(&spec, &bx).unwrap();
        assert!(!grants.iter().any(|grant| grant.path == share));
        assert!(grants.iter().any(|grant| {
            grant.path == bx.get_volume_image_path("scratch") && grant.access == Access::ReadWrite
        }));
        let moved = base.join("moved");
        std::fs::rename(&share, &moved).unwrap();
        crate::sys::symlink_dir(&moved, &share).unwrap();
        spec.mode = terra_protocol::PlanMode::Run;
        assert!(build_sandbox_grants(&spec, &bx).is_err());
    }

    /// What a VM worker launch hands the worker besides its grants (`supervisor.rs` and, for a
    /// foreground boot, `boot.rs`), with the gates of what a host process reads back from it.
    const WORKER_CHANNELS: [(&str, &[&str]); 9] = [
        ("stdin boot spec: only the worker reads it", &[]),
        ("stdout ready byte", &["message:supervisor/ready"]),
        (
            "stderr launcher.log, replayed on a failed boot",
            &["host:terminal"],
        ),
        ("descriptor 3 run lock, held writable", &["host:run-lock"]),
        (
            "network process",
            &["message:network/Open", "message:network/GuestFrame"],
        ),
        (
            "descriptor 10 agent listener, relays the guest agent's replies",
            &[
                "message:session/AgentOutput",
                "message:session/SessionControlReply",
                "message:files/FileReply",
            ],
        ),
        ("control listener: the CLI only writes the stop byte", &[]),
        (
            "Windows symlink broker socket",
            &["message:symlink-broker/SymlinkRequest"],
        ),
        ("macOS descriptor 9 only signals launch activation", &[]),
    ];

    /// The gates of what `terra <verb>` reads; panics for a verb nobody has classified.
    fn verb_reads(verb: &str) -> &'static [&'static str] {
        match verb {
            "" | "setup" => &[
                "host:share-roots",
                "host:recipe",
                "host:run-lock",
                "host:images",
                "host:runtime-logs",
                "message:supervisor/ready",
                "message:session/AgentOutput",
                "host:terminal",
            ],
            "exec" => &[
                "host:run-lock",
                "message:session/AgentOutput",
                "host:terminal",
            ],
            "put" => &[
                "host:run-lock",
                "host:put-source",
                "message:files/FileReply",
            ],
            "get" => &[
                "host:run-lock",
                "host:get-destination",
                "message:files/FileReply",
            ],
            "logs" => &["host:runtime-logs", "host:run-lock", "host:terminal"],
            "sessions" | "detach" => &[
                "host:run-lock",
                "message:session/SessionControlReply",
                "host:terminal",
            ],
            "show" => &["host:recipe", "host:images", "host:terminal"],
            "reconfigure" | "storage import" => &[
                "host:recipe",
                "host:run-lock",
                "host:images",
                "host:terminal",
            ],
            "ls" | "stop" => &["host:run-lock"],
            "rm" | "prune" => &["host:run-lock", "host:runtime-logs", "host:images"],
            "storage" | "storage show" | "storage export" | "storage prune" => {
                &["host:images", "host:run-lock"]
            }
            "completions" => &[],
            other => panic!("classify the gates `terra {other}` reads"),
        }
    }

    fn collect_verbs(command: &clap::Command, prefix: &str, verbs: &mut Vec<String>) {
        for verb in command.get_subcommands() {
            let name = format!("{prefix}{}", verb.get_name());
            collect_verbs(verb, &format!("{name} "), verbs);
            verbs.push(name);
        }
    }

    /// Every input a host process takes from where the guest or the VM worker can write is a gate
    /// in `scripts/checks/boundary-gates.json`, and the record names no other `host:` or
    /// supervisor gate. The inputs are what the host reads beneath each writable grant (built
    /// here for a recipe that uses every kind, in both setup and run boots) and back from each
    /// `WORKER_CHANNELS`. A new writable grant or CLI verb at any
    /// depth fails here until it is classified, and every gate a verb or channel reads must be in
    /// the record.
    #[test]
    fn every_guest_written_input_the_host_reads_is_a_recorded_boundary_gate() {
        use clap::CommandFactory as _;
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let box_dir = base.join("box");
        let share = base.join("share");
        let setup_share = base.join("setup");
        for directory in [&box_dir, &share, &setup_share] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let bx = BoxRef::from_state_dir(box_dir, &base);
        let mut spec = spec(&base, PlanMode::Run);
        for (mounts, host, guest) in [
            (&mut spec.recipe.workload.mounts, share, "/share"),
            (&mut spec.recipe.setup.mounts, setup_share, "/setup"),
        ] {
            mounts.push(Mount {
                host,
                guest: guest.into(),
                mode: MountMode::ReadWrite,
            });
        }
        spec.recipe.volumes.push(Volume {
            name: "data".into(),
            guest: Some("/data".into()),
            rootfs_overlay: false,
            size_mib: 8,
            lifetime: VolumeLifetime::Box,
        });
        let images = [
            bx.get_dir().join(state::ROOTFS_FILE),
            bx.get_volume_image_path("data"),
        ];
        let is_host_gate =
            |gate: &&str| gate.starts_with("host:") || gate.starts_with("message:supervisor/");
        let channel_gates: Vec<&str> = WORKER_CHANNELS
            .into_iter()
            .flat_map(|(_, gates)| gates.iter().copied())
            .collect();
        let mut gates: std::collections::BTreeSet<&str> =
            channel_gates.iter().copied().filter(is_host_gate).collect();
        for mode in [PlanMode::Setup, PlanMode::Run] {
            spec.mode = mode;
            for grant in build_sandbox_grants(&spec, &bx).unwrap() {
                if grant.access == Access::ReadOnly {
                    continue;
                }
                gates.extend(if grant.directory.is_some() {
                    [
                        "host:share-roots",
                        "host:recipe",
                        "host:put-source",
                        "host:get-destination",
                    ]
                    .as_slice()
                } else if grant.path == bx.get_dir().join(state::RUNTIME_LOG_DIR) {
                    &["host:runtime-logs"]
                } else if images.contains(&grant.path) {
                    &["host:images"]
                } else {
                    panic!("classify what the host reads from {}", grant.path.display())
                });
            }
        }
        let record: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            include_str!("../../../../scripts/checks/boundary-gates.json"),
        )
        .unwrap();
        let recorded = record
            .keys()
            .map(String::as_str)
            .filter(is_host_gate)
            .collect();
        assert_eq!(gates, recorded);
        let mut verbs = vec![String::new()];
        collect_verbs(&crate::cli::Cli::command(), "", &mut verbs);
        let verb_gates = verbs.iter().flat_map(|verb| verb_reads(verb));
        for gate in channel_gates.into_iter().chain(verb_gates.copied()) {
            assert!(record.contains_key(gate), "a channel or verb reads {gate}");
        }
    }

    /// Setup's host sandbox grants only its own mounts with configured access.
    #[test]
    fn setup_grants_honor_access_and_exclude_workload_shares() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let box_dir = base.join("box");
        let setup_share = base.join("setup");
        let workload_share = base.join("workload");
        for directory in [&box_dir, &setup_share, &workload_share] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let bx = BoxRef::from_state_dir(box_dir, &base);
        let mut spec = spec(&base, PlanMode::Setup);
        spec.recipe.setup.mounts.push(Mount {
            host: setup_share.clone(),
            guest: "/setup".into(),
            mode: MountMode::ReadWrite,
        });
        spec.recipe.workload.mounts.push(Mount {
            host: workload_share.clone(),
            guest: "/work".into(),
            mode: MountMode::ReadWrite,
        });
        for (mode, expected_access) in [
            (MountMode::ReadWrite, Access::ReadWrite),
            (MountMode::ReadOnly, Access::ReadOnly),
        ] {
            spec.recipe.setup.mounts[0].mode = mode;
            let grants = build_sandbox_grants(&spec, &bx).unwrap();
            assert!(grants.iter().any(|grant| {
                grant.path == setup_share
                    && grant.access == expected_access
                    && grant.directory.is_some()
            }));
            assert!(!grants.iter().any(|grant| grant.path == workload_share));
        }
    }

    /// The worker's sandbox grants the root image exactly the access the disk
    /// is opened with, so a read-only boot cannot reopen it for writing.
    #[test]
    fn the_root_image_grant_follows_the_boots_rootfs_access() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let box_dir = base.join("box");
        std::fs::create_dir_all(&box_dir).unwrap();
        let bx = BoxRef::from_state_dir(box_dir, &base);
        let rootfs = bx.get_dir().join(state::ROOTFS_FILE);
        let rootfs_grant = |mode, rootfs_readonly| {
            let mut spec = spec(&base, mode);
            spec.recipe.hw.rootfs_readonly = rootfs_readonly;
            build_sandbox_grants(&spec, &bx)
                .unwrap()
                .into_iter()
                .filter(|grant| grant.path == rootfs)
                .map(|grant| grant.access)
                .collect::<Vec<_>>()
        };
        assert_eq!(rootfs_grant(PlanMode::Run, true), [Access::ReadOnly]);
        assert_eq!(rootfs_grant(PlanMode::Setup, true), [Access::ReadWrite]);
        assert_eq!(rootfs_grant(PlanMode::Run, false), [Access::ReadWrite]);
    }

    fn spec(project_dir: &Path, mode: PlanMode) -> BootSpec {
        BootSpec {
            recipe: Recipe::default(),
            project_dir: project_dir.to_path_buf(),
            root: false,
            mode,
            foreground: false,
            broker_listeners: None,
        }
    }
}
