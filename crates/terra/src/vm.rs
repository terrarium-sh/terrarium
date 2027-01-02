//! Configuring the component VMM and the boot plan it sends to the guest.

pub mod boot;
#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
))]
mod component;
mod launcher;
pub(crate) mod supervisor;
#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
))]
pub use component::run;
pub mod image;
mod resources;

use self::boot::BootSpec;
use crate::policy::network;
use crate::recipe::MountMode;
use crate::render::{format_workload_line, redact_recipe_env};
#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
)))]
use anyhow::bail;
use anyhow::{Context as _, Result};
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::Read as _;
use std::path::Path;
use terra_protocol::{
    Net, Plan, PlanMode, RootfsMount, Share, VolumeMount, WORKLOAD_ID, WORKLOAD_USER_NAME,
};
use terra_runtime::component::AccessMode;

pub(crate) use terra_runtime::machine::MAX_GUEST_STORAGE_DEVICES;

fn read_host_timezone() -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        const MAX_TIMEZONE_BYTES: u64 = 1 << 20;

        let mut bytes = Vec::new();
        (File::open("/etc/localtime")
            .and_then(|file| file.take(MAX_TIMEZONE_BYTES + 1).read_to_end(&mut bytes))
            .is_ok()
            && bytes.len() as u64 <= MAX_TIMEZONE_BYTES
            && bytes.starts_with(b"TZif"))
        .then_some(bytes)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
)))]
#[allow(clippy::unused_async)]
pub async fn run(
    _spec: &BootSpec,
    _bx: &crate::state::BoxRef,
    _on_ready: impl FnOnce() + Send,
) -> Result<std::process::ExitCode> {
    bail!(
        "VM execution requires Linux x86_64/aarch64, macOS Apple Silicon, or Windows x86_64/aarch64"
    )
}

pub(crate) fn encode_boot_plan(spec: &BootSpec, box_name: &str) -> Result<Vec<u8>> {
    terra_protocol::encode_frame(&build_plan(spec, box_name)?)
        .context("boot plan exceeds its encoded size limit; reduce the recipe or environment")
}

pub(crate) fn rootfs_access(spec: &BootSpec) -> AccessMode {
    match spec.mode {
        PlanMode::Run if spec.recipe.hw.rootfs_readonly => AccessMode::ReadOnly,
        PlanMode::Setup | PlanMode::Run => AccessMode::ReadWrite,
    }
}

fn build_shares(spec: &BootSpec) -> Vec<Share> {
    spec.active_mounts()
        .iter()
        .enumerate()
        .map(|(index, mount)| Share {
            tag: terra_runtime::component::share::share_tag(index),
            guest: mount.guest.to_string_lossy().into_owned(),
            readonly: mount.mode == MountMode::ReadOnly,
        })
        .collect()
}

fn build_volumes(recipe: &crate::recipe::Recipe) -> Vec<VolumeMount> {
    recipe
        .volumes
        .iter()
        .enumerate()
        .filter_map(|(index, volume)| {
            Some(VolumeMount {
                dev: terra_protocol::to_volume_device(index),
                guest: volume.guest.as_ref()?.to_string_lossy().into_owned(),
            })
        })
        .collect()
}

fn collect_published_ports(ports: &[String]) -> Result<(Vec<u16>, Vec<u16>)> {
    let mut tcp = Vec::new();
    let mut udp = Vec::new();
    for mapping in network::rules::parse_port_mappings(ports)? {
        match mapping.transport {
            terra_protocol::network::ResourceKind::Tcp => tcp.push(mapping.guest),
            terra_protocol::network::ResourceKind::Udp => udp.push(mapping.guest),
        }
    }
    tcp.sort_unstable();
    tcp.dedup();
    udp.sort_unstable();
    udp.dedup();
    Ok((tcp, udp))
}

fn build_rootfs(spec: &BootSpec) -> RootfsMount {
    match rootfs_access(spec) {
        AccessMode::ReadWrite => RootfsMount::Writable,
        AccessMode::ReadOnly => match spec
            .recipe
            .volumes
            .iter()
            .position(|volume| volume.rootfs_overlay)
        {
            Some(index) => RootfsMount::Overlay {
                upper_dev: terra_protocol::to_volume_device(index),
            },
            None => RootfsMount::ReadOnly,
        },
    }
}

/// The plan the agent runs as PID 1, resolved from the recipe.
fn build_plan(spec: &BootSpec, box_name: &str) -> Result<Plan> {
    let recipe = &spec.recipe;
    let rootfs = build_rootfs(spec);
    let sandbox_info = generate_sandbox_info(spec, &rootfs);
    let hostname = crate::name::box_hostname(box_name);
    let shares = build_shares(spec);
    let volumes = build_volumes(recipe);
    let network = spec.active_network();
    let net = if network.enabled {
        Net::Brokered
    } else {
        Net::LocalOnly
    };
    let (published_ports, published_udp_ports) = collect_published_ports(&network.ports)?;
    let env = recipe.env.clone();
    let host_tz = read_host_timezone();
    let workload_workdir = recipe
        .workload
        .workdir
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());

    let plan = match spec.mode {
        PlanMode::Setup => Plan {
            mode: PlanMode::Setup,
            hostname,
            workdir: Some(
                recipe
                    .setup
                    .workdir
                    .as_deref()
                    .unwrap_or(Path::new("/"))
                    .to_string_lossy()
                    .into_owned(),
            ),
            shares,
            mount_points: recipe
                .workload
                .mounts
                .iter()
                .map(|mount| mount.guest.to_string_lossy().into_owned())
                .collect(),
            volumes,
            net,
            published_ports,
            published_udp_ports,
            env,
            as_root: true,
            rootfs,
            sudo: Vec::new(),
            setup: recipe.setup.run.clone(),
            on_start: Vec::new(),
            pre_stop: Vec::new(),
            daemons: Vec::new(),
            await_initial_session: true,
            workload: None,
            workload_workdir: Some(
                workload_workdir.unwrap_or_else(|| terra_protocol::WORKLOAD_HOME.to_owned()),
            ),
            sandbox_info,
            host_tz,
        },
        PlanMode::Run => Plan {
            mode: PlanMode::Run,
            hostname,
            workdir: workload_workdir,
            shares,
            mount_points: Vec::new(),
            volumes,
            net,
            published_ports,
            published_udp_ports,
            env,
            as_root: spec.root,
            rootfs,
            sudo: recipe.workload.sudo.clone(),
            setup: Vec::new(),
            on_start: recipe.workload.on_start.clone(),
            pre_stop: recipe.workload.pre_stop.clone(),
            daemons: recipe.workload.daemons.clone(),
            await_initial_session: spec.foreground,
            workload: recipe.workload.run.clone(),
            workload_workdir: None,
            sandbox_info,
            host_tz,
        },
    };
    plan.validate_network()?;
    Ok(plan)
}

/// What the agent writes to `/terra/README.md`, so an AI agent looking
/// around the box finds an explanation instead of guessing.
#[must_use]
fn generate_sandbox_info(spec: &BootSpec, rootfs: &RootfsMount) -> String {
    match spec.mode {
        PlanMode::Setup => return String::new(),
        PlanMode::Run => {}
    }
    let recipe = &spec.recipe;
    let yaml = yaml_serde::to_value(redact_recipe_env(recipe))
        .and_then(|mut value| {
            if let yaml_serde::Value::Mapping(fields) = &mut value {
                fields.remove("setup");
                fields.remove("env_file");
            }
            yaml_serde::to_string(&value)
        })
        .unwrap_or_default();
    let who = if spec.root {
        "`root`".to_string()
    } else {
        format!("`{WORKLOAD_USER_NAME}` (uid {WORKLOAD_ID}, non-root)")
    };
    format!(
        include_str!("sandbox_readme.md"),
        who = who,
        rootfs = match rootfs {
            RootfsMount::Writable => {
                "The root filesystem is a private disk image. It PERSISTS across restarts of \
                 this sandbox; setting the box up again or removing it clears it. Its size is capped, \
                 so it can fill up: writes past the cap fail with ENOSPC."
            }
            RootfsMount::ReadOnly => {
                "The root filesystem is READ-ONLY: every write to it fails with EROFS, as \
                 root too. `/tmp`, `/var/tmp` and `/run` are in-memory and reset on every \
                 boot; only the `workload.mounts` and the `lifetime: box` or `lifetime: setup` \
                 volumes below keep data."
            }
            RootfsMount::Overlay { .. } => {
                "The root filesystem is writable for this boot only: writes go to the \
                 `rootfs_overlay` volume and are gone after a restart; only the `workload.mounts` and \
                 the `lifetime: box` or `lifetime: setup` volumes below keep data."
            }
        },
        cmd = format_workload_line(&recipe.workload),
        yaml = yaml,
        egress = network::describe(&recipe.workload.network),
        network_mode = if recipe.workload.network.enabled {
            "External TCP and UDP use the filtered network vsock connection. DNS uses the guest resolver at `127.0.0.53`."
        } else {
            "Local-only networking: external connections and DNS resolution are disabled."
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{Mount, Recipe, Volume, VolumeLifetime};
    use std::assert_matches;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn build_run_spec(recipe: Recipe) -> BootSpec {
        BootSpec {
            recipe,
            project_dir: PathBuf::from("/project"),
            root: false,
            mode: PlanMode::Run,
            foreground: false,
            broker_listeners: None,
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn accepted_storage_count_fits_native_layout() {
        use terra_runtime::machine::build_machine_layout;

        for volumes in 0..=MAX_GUEST_STORAGE_DEVICES {
            let shares = MAX_GUEST_STORAGE_DEVICES - volumes;
            assert!(build_machine_layout(512 << 20, 2 + volumes, shares).is_ok());
        }
    }

    /// The guest README exposes runtime configuration without provisioning details.
    #[test]
    fn sandbox_info_contains_only_runtime_configuration() {
        let recipe: Recipe = yaml_serde::from_str(
            "hw: {rootfs_readonly: true}\n\
             setup:\n  run: [PRIVATE_BUILD_COMMAND]\n  workdir: /PRIVATE_BUILD_DIR\n  mounts: [/PRIVATE_BUILD_INPUT:/PRIVATE_BUILD_DIR:rw]\n\
             workload:\n  run: make setup\n  mounts: [/project:/work:ro]\n\
             env_file: /PRIVATE_ENV_FILE\n\
             env: {TOKEN: PRIVATE_ENV_VALUE}\n",
        )
        .unwrap();
        let info = |mode| {
            build_plan(
                &BootSpec {
                    recipe: recipe.clone(),
                    project_dir: PathBuf::from("/project"),
                    root: false,
                    mode,
                    foreground: false,
                    broker_listeners: None,
                },
                "dev",
            )
            .unwrap()
            .sandbox_info
        };
        assert_eq!(info(PlanMode::Setup), "");
        let run = info(PlanMode::Run);
        assert!(!run.contains("PRIVATE_BUILD"), "{run}");
        assert!(!run.contains("PRIVATE_ENV_FILE"), "{run}");
        assert!(!run.contains("PRIVATE_ENV_VALUE"), "{run}");
        let yaml = run
            .split_once("```yaml\n")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0;
        let config: yaml_serde::Value = yaml_serde::from_str(yaml).unwrap();
        assert!(config.get("setup").is_none(), "{run}");
        assert!(config.get("env_file").is_none(), "{run}");
        assert_eq!(
            config["workload"],
            yaml_serde::to_value(&recipe.workload).unwrap()
        );
        assert!(run.contains("You run as `terri`"), "{run}");
        assert!(run.contains("READ-ONLY"), "{run}");
        assert!(
            run.contains("`workload.mounts` listed below are shared"),
            "{run}"
        );
    }

    /// An agent reading the README acts on it, so the root filesystem line must
    /// match the boot: writes to a read-only root fail, they do not persist.
    #[test]
    fn sandbox_info_says_whether_the_root_keeps_writes() {
        let mut spec = build_run_spec(Recipe::default());
        let writable = build_plan(&spec, "dev").unwrap().sandbox_info;
        assert!(
            writable.contains("It PERSISTS across restarts"),
            "{writable}"
        );
        assert!(!writable.contains("READ-ONLY"), "{writable}");
        spec.recipe.hw.rootfs_readonly = true;
        let readonly = build_plan(&spec, "dev").unwrap().sandbox_info;
        assert!(
            readonly.contains("READ-ONLY: every write to it fails with EROFS"),
            "{readonly}"
        );
        assert!(!readonly.contains("PERSISTS"), "{readonly}");
    }

    #[test]
    fn sandbox_info_carries_the_resolved_recipe_as_yaml() {
        let mut recipe: Recipe = yaml_serde::from_str("workload:\n  run: make\n").unwrap();
        recipe.workload.mounts = vec![Mount {
            host: PathBuf::from("/srv/models"),
            guest: PathBuf::from("/models"),
            mode: MountMode::ReadOnly,
        }];
        let mut spec = build_run_spec(recipe);
        let info = build_plan(&spec, "dev").unwrap().sandbox_info;
        assert!(info.contains("# Terrarium sandbox"));
        assert!(info.contains("`make`"));
        assert!(info.contains("(uid 1000, non-root)"));
        assert!(info.contains("```yaml"), "{info}");
        assert!(info.contains("- /srv/models:/models:ro"), "{info}");
        assert!(
            info.contains("`workload.mounts` are host directories shared"),
            "{info}"
        );
        assert!(
            info.contains("`workload.sudo` lists the commands"),
            "{info}"
        );

        // --root: no privilege drop, and the doc says so.
        spec.root = true;
        let root = build_plan(&spec, "dev").unwrap().sandbox_info;
        assert!(root.contains("You run as `root`"), "{root}");
    }

    /// The plan is the guest's whole contract: exec line in exec order, env in
    /// the plan and only there, devices and stop mode as the recipe sets them.
    #[test]
    fn the_plan_carries_the_resolved_recipe() {
        let mut recipe: Recipe = yaml_serde::from_str("workload:\n  run: make\n").unwrap();
        recipe.env = BTreeMap::from([("API_KEY".to_string(), "sk-super-secret".to_string())]);
        recipe.workload.daemons = vec!["ascend --serve".into()];
        let spec = BootSpec {
            recipe,
            project_dir: PathBuf::from("/proj"),
            root: false,
            mode: PlanMode::Run,
            foreground: false,
            broker_listeners: None,
        };
        let mut spec = spec;
        spec.recipe.workload.mounts = vec![Mount {
            host: "/host/work".into(),
            guest: "/work".into(),
            mode: MountMode::ReadOnly,
        }];
        spec.recipe.volumes = vec![Volume {
            name: "data".into(),
            guest: Some("/data".into()),
            rootfs_overlay: false,
            size_mib: 1,
            lifetime: VolumeLifetime::Box,
        }];
        let plan = build_plan(&spec, "My_Box").unwrap();

        assert_eq!(plan.hostname, "my-box");
        assert_eq!(plan.workload.as_deref(), Some("make"));
        assert_eq!(plan.daemons, ["ascend --serve"]);
        assert_eq!(plan.env["API_KEY"], "sk-super-secret");
        assert!(!plan.sandbox_info.contains("sk-super-secret"));
        assert_matches!(plan.mode, PlanMode::Run);
        assert_eq!(plan.shares[0].guest, "/work");
        assert!(plan.shares[0].readonly);
        assert_eq!(plan.volumes[0].dev, "/dev/vdc");
        assert_eq!(plan.volumes[0].guest, "/data");
        assert_eq!(plan.net, Net::Brokered);
        spec.recipe.workload.network.enabled = false;
        assert_eq!(build_plan(&spec, "dev").unwrap().net, Net::LocalOnly);
        let foreground = BootSpec {
            foreground: true,
            ..spec
        };
        let foreground_plan = build_plan(&foreground, "dev").unwrap();
        assert!(foreground_plan.await_initial_session);
    }

    /// A setup plan attaches only setup shares with configured access, carries
    /// the setup workdir and commands, names the runtime directories to bake,
    /// and takes its networking and published ports from `setup.network`.
    #[test]
    fn a_setup_plan_is_phase_scoped_and_publishes_its_own_ports() {
        let mut recipe: Recipe = yaml_serde::from_str(
            "setup:\n  run: [echo setup]\n  workdir: /setup\n  mounts: [/host/setup:/setup:rw]\n\
             workload:\n  workdir: /work\n  mounts: [/host/work:/work:rw]\n",
        )
        .unwrap();
        recipe.workload.network.ports = vec!["8080:80".into()];
        recipe.setup.network.ports = vec!["9000:90".into()];
        recipe.workload.run = Some("echo workload".into());
        recipe.workload.sudo = vec!["apk".into()];
        recipe.workload.on_start = vec!["echo start".into()];
        recipe.workload.pre_stop = vec!["echo stop".into()];
        recipe.workload.daemons = vec!["sleep 60".into()];
        let spec = BootSpec {
            recipe,
            project_dir: PathBuf::from("/proj"),
            root: false,
            mode: PlanMode::Setup,
            foreground: false,
            broker_listeners: None,
        };
        let plan = build_plan(&spec, "dev").unwrap();
        assert_eq!(plan.shares.len(), 1);
        assert_eq!(plan.shares[0].guest, "/setup");
        assert!(!plan.shares[0].readonly);
        assert_eq!(plan.workdir.as_deref(), Some("/setup"));
        assert_eq!(plan.setup, ["echo setup"]);
        assert_eq!(plan.mount_points, ["/work"]);
        assert_eq!(plan.workload_workdir.as_deref(), Some("/work"));
        assert_eq!(plan.published_ports, [90]);
        assert_eq!(plan.net, Net::Brokered);
        assert!(plan.workload.is_none());
        assert_eq!(plan.sudo, [] as [String; 0]);
        assert_eq!(plan.on_start, [] as [String; 0]);
        assert_eq!(plan.pre_stop, [] as [String; 0]);
        assert_eq!(plan.daemons, [] as [String; 0]);

        let mut run = spec;
        run.mode = PlanMode::Run;
        let plan = build_plan(&run, "dev").unwrap();
        assert_eq!(plan.shares[0].guest, "/work");
        assert!(!plan.shares[0].readonly);
        assert_eq!(plan.workdir.as_deref(), Some("/work"));
        assert_eq!(plan.setup, [] as [String; 0]);
        assert_eq!(plan.mount_points, [] as [String; 0]);
        assert!(plan.workload_workdir.is_none());
        assert_eq!(plan.workload.as_deref(), Some("echo workload"));
        assert_eq!(plan.sudo, ["apk"]);
        assert_eq!(plan.on_start, ["echo start"]);
        assert_eq!(plan.pre_stop, ["echo stop"]);
        assert_eq!(plan.daemons, ["sleep 60"]);
        assert_eq!(plan.published_ports, [80]);
        assert_eq!(plan.net, Net::Brokered);
    }

    /// Setup must restore even the default workdir before the root becomes read-only.
    #[test]
    fn setup_prepares_the_default_workload_directory() {
        let spec = BootSpec {
            recipe: Recipe::default(),
            project_dir: PathBuf::from("/proj"),
            root: false,
            mode: PlanMode::Setup,
            foreground: false,
            broker_listeners: None,
        };
        let plan = build_plan(&spec, "dev").unwrap();
        assert_eq!(
            plan.workload_workdir.as_deref(),
            Some(terra_protocol::WORKLOAD_HOME)
        );
    }

    /// Setup with networking off runs local-only and publishes nothing, even
    /// when the workload publishes ports.
    #[test]
    fn a_setup_plan_with_networking_off_publishes_no_ports() {
        let mut recipe: Recipe =
            yaml_serde::from_str("setup: {network: {enabled: false}}").unwrap();
        recipe.workload.network.ports = vec!["8080:80".into()];
        let spec = BootSpec {
            recipe,
            project_dir: PathBuf::from("/proj"),
            root: false,
            mode: PlanMode::Setup,
            foreground: false,
            broker_listeners: None,
        };
        let plan = build_plan(&spec, "dev").unwrap();
        assert_eq!(plan.published_ports, [] as [u16; 0]);
        assert_eq!(plan.net, Net::LocalOnly);
    }

    /// The disk the host opens and the plan the agent reads come from one
    /// decision, so the agent never mounts a read-only device writable.
    #[test]
    fn only_a_run_boot_of_a_read_only_box_gets_a_read_only_root() {
        let spec = |mode, rootfs_readonly| {
            let mut recipe: Recipe = yaml_serde::from_str("{}").unwrap();
            recipe.hw.rootfs_readonly = rootfs_readonly;
            BootSpec {
                recipe,
                project_dir: PathBuf::from("/project"),
                root: false,
                mode,
                foreground: false,
                broker_listeners: None,
            }
        };
        for (mode, rootfs_readonly, expected) in [
            (PlanMode::Run, true, AccessMode::ReadOnly),
            (PlanMode::Setup, true, AccessMode::ReadWrite),
            (PlanMode::Run, false, AccessMode::ReadWrite),
        ] {
            let spec = spec(mode, rootfs_readonly);
            assert_eq!(
                rootfs_access(&spec),
                expected,
                "{mode:?}, {rootfs_readonly}"
            );
            assert_eq!(
                build_plan(&spec, "dev").unwrap().rootfs,
                match expected {
                    AccessMode::ReadOnly => RootfsMount::ReadOnly,
                    AccessMode::ReadWrite => RootfsMount::Writable,
                },
                "{mode:?}, {rootfs_readonly}"
            );
        }
    }

    #[test]
    fn a_setup_boot_waits_for_its_console_before_running_hooks() {
        let spec = BootSpec {
            recipe: yaml_serde::from_str("{}").unwrap(),
            project_dir: PathBuf::from("/proj"),
            root: false,
            mode: PlanMode::Setup,
            foreground: false,
            broker_listeners: None,
        };
        assert!(build_plan(&spec, "dev").unwrap().await_initial_session);
    }

    /// A setup boot installs software into the box's filesystem, so it runs as guest
    /// root however the boot was spelled - and a workload boot never inherits
    /// that. Read off the mode here rather than written onto the spec on the
    /// way in, which left two places deciding one thing.
    #[test]
    fn a_setup_boot_is_guest_root_and_a_workload_boot_is_not() {
        let spec = |root, mode| BootSpec {
            recipe: yaml_serde::from_str("{}").unwrap(),
            project_dir: PathBuf::from("/proj"),
            root,
            mode,
            foreground: false,
            broker_listeners: None,
        };
        let plan = |root, mode| build_plan(&spec(root, mode), "dev").unwrap().as_root;

        assert!(plan(false, PlanMode::Setup), "a setup boot is root");
        assert!(plan(true, PlanMode::Setup));
        // …and it does not leak into the boot that follows it.
        assert!(!plan(false, PlanMode::Run), "a workload boot is not");
        assert!(plan(true, PlanMode::Run), "--root still reaches the plan");
    }

    /// `sandbox_info` is a file every guest process can read: names are
    /// useful, values would hand the recipe's secrets to all of them.
    #[test]
    fn sandbox_info_names_env_vars_without_their_values() {
        let recipe = Recipe {
            env: BTreeMap::from([("API_KEY".to_string(), "sk-super-secret".to_string())]),
            ..yaml_serde::from_str("{}").unwrap()
        };
        let info = build_plan(&build_run_spec(recipe), "dev")
            .unwrap()
            .sandbox_info;
        assert!(info.contains("API_KEY"), "the name should still be shown");
        assert!(!info.contains("sk-super-secret"), "{info}");
    }

    fn overlay_spec(mode: PlanMode) -> BootSpec {
        let volume = |name: &str, guest: Option<&str>| Volume {
            name: name.into(),
            guest: guest.map(PathBuf::from),
            rootfs_overlay: guest.is_none(),
            size_mib: 64,
            lifetime: VolumeLifetime::Boot,
        };
        let mut recipe = Recipe::default();
        recipe.hw.rootfs_readonly = true;
        recipe.volumes = vec![
            volume("before", Some("/before")),
            volume("changes", None),
            volume("after", Some("/after")),
        ];
        BootSpec {
            recipe,
            project_dir: PathBuf::from("/project"),
            root: false,
            mode,
            foreground: false,
            broker_listeners: None,
        }
    }

    /// The overlay keeps its slot among the attached disks, so the guest
    /// volumes around it keep theirs, and it is not also mounted at a path.
    #[test]
    fn a_run_plan_puts_the_overlay_device_in_rootfs_not_in_volumes() {
        let plan = build_plan(&overlay_spec(PlanMode::Run), "dev").unwrap();
        assert_eq!(
            plan.rootfs,
            RootfsMount::Overlay {
                upper_dev: terra_protocol::to_volume_device(1)
            }
        );
        let devices: Vec<_> = plan
            .volumes
            .iter()
            .map(|volume| volume.dev.clone())
            .collect();
        assert_eq!(
            devices,
            [
                terra_protocol::to_volume_device(0),
                terra_protocol::to_volume_device(2)
            ]
        );
        assert_eq!(plan.volumes[0].guest, "/before");
        assert_eq!(plan.volumes[1].guest, "/after");
    }

    /// Setup writes the root itself; its plan keeps the guest volumes only for
    /// their mount points and carries no overlay.
    #[test]
    fn setups_plan_has_a_writable_root_and_no_overlay() {
        let plan = build_plan(&overlay_spec(PlanMode::Setup), "dev").unwrap();
        assert_eq!(plan.rootfs, RootfsMount::Writable);
        assert_eq!(plan.volumes.len(), 2);
        let info = &plan.sandbox_info;
        assert!(!info.contains("writable for this boot only"), "{info}");
    }

    /// An agent reading the README must learn where its root writes go: the
    /// root line points at the volume the YAML below lists.
    #[test]
    fn sandbox_info_says_root_writes_go_to_the_overlay_volume() {
        let info = build_plan(&overlay_spec(PlanMode::Run), "dev")
            .unwrap()
            .sandbox_info;
        assert!(
            info.contains("writable for this boot only: writes go to the `rootfs_overlay` volume"),
            "{info}"
        );
        assert!(info.contains("rootfs_overlay: true"), "{info}");
        assert!(!info.contains("READ-ONLY"), "{info}");
    }
}
