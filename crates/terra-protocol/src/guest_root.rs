//! The guest root image's fixed layout and workload identity, shared by the image build and the agent.

/// tmpfs directory the agent fills from the plan on every boot.
pub const PER_BOOT_DIR: &str = "/run/terra";
/// Bind of [`PER_BOOT_DIR`] outside `/run` that [`PER_BOOT_LINKS`] point into;
/// see `the_image_ships_the_identity_and_regenerates_per_boot_files`.
pub const PER_BOOT_LINK_DIR: &str = "/etc/terra";
// The per-boot files' names inside `PER_BOOT_DIR`.
pub const PER_BOOT_RESOLV_CONF: &str = "resolv.conf";
pub const PER_BOOT_DOAS_CONF: &str = "doas.conf";
pub const PER_BOOT_DOAS_DIR: &str = "doas.d";
pub const PER_BOOT_LOCALTIME: &str = "localtime";
pub const PER_BOOT_SANDBOX_INFO: &str = "README.md";

/// Root paths linked to the per-boot file of that name in [`PER_BOOT_LINK_DIR`].
pub const PER_BOOT_LINKS: [(&str, &str); 5] = [
    ("/etc/resolv.conf", PER_BOOT_RESOLV_CONF),
    ("/etc/doas.conf", PER_BOOT_DOAS_CONF),
    ("/etc/doas.d", PER_BOOT_DOAS_DIR),
    ("/etc/localtime", PER_BOOT_LOCALTIME),
    ("/terra/README.md", PER_BOOT_SANDBOX_INFO),
];

/// Restores [`PER_BOOT_LINKS`] after commands such as `sed -i` replace the symlinks.
#[cfg(unix)]
pub fn link_per_boot_files(root: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join(PER_BOOT_LINK_DIR.trim_start_matches('/')))?;
    for (link, name) in PER_BOOT_LINKS {
        let link = root.join(link.trim_start_matches('/'));
        match std::fs::symlink_metadata(&link) {
            Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&link)?,
            Ok(_) => std::fs::remove_file(&link)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(std::path::Path::new(PER_BOOT_LINK_DIR).join(name), &link)?;
    }
    Ok(())
}

/// Runs every recipe shell line (hooks, daemons, the workload's `run`) and is
/// the interactive workload when `run` is unset.
pub const RECIPE_SHELL: &str = "/bin/sh";

/// Workload user name (cosmetic, for shell prompts).
pub const WORKLOAD_USER_NAME: &str = "terri";

/// The non-root workload user's uid and gid.
pub const WORKLOAD_ID: u32 = 1000;

pub const WORKLOAD_HOME: &str = "/home/terri";

/// The longest word doas reads from its policy.
pub const MAX_SUDO_COMMAND_BYTES: usize = 1023;

/// The doas rule that lets the workload user run `command` as root, or `None` when doas cannot
/// name that command. One rule doas cannot read revokes every other grant.
#[must_use]
pub fn render_sudo_rule(command: &str) -> Option<String> {
    let is_supported = !command.is_empty()
        && command.len() <= MAX_SUDO_COMMAND_BYTES
        && !command
            .contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\'));
    // Quoted, because a bare `permit` or `args` is a doas keyword.
    is_supported.then(|| format!("permit nopass {WORKLOAD_ID} cmd \"{command}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The image's doas read each accepted command back as itself, and each refused one either
    /// breaks its policy or names another command.
    #[test]
    fn sudo_rules_exist_only_for_commands_doas_can_name() {
        let longest = "a".repeat(MAX_SUDO_COMMAND_BYTES);
        for command in ["apk", "/bin/ls", "permit", "args", "a#b", "a{b}", &longest] {
            assert_eq!(
                render_sudo_rule(command).unwrap(),
                format!("permit nopass 1000 cmd \"{command}\"")
            );
        }
        let too_long = "a".repeat(MAX_SUDO_COMMAND_BYTES + 1);
        for command in [
            "",
            " ",
            "apk add",
            "apk\t",
            "apk\ndoas",
            "a\u{7}pk",
            "a\0",
            "a\"b",
            "a\\b",
            &too_long,
        ] {
            assert_eq!(render_sudo_rule(command), None, "{command:?}");
        }
    }

    #[test]
    fn match_workload_home_to_user() {
        assert_eq!(WORKLOAD_HOME, format!("/home/{WORKLOAD_USER_NAME}"));
    }

    #[test]
    fn every_link_names_a_per_boot_file_and_none_repeats() {
        let mut links = std::collections::BTreeSet::new();
        for (link, name) in PER_BOOT_LINKS {
            assert!(!name.is_empty() && !name.contains('/'), "{link} -> {name}");
            assert!(link.starts_with('/') && !link.starts_with(PER_BOOT_DIR));
            assert!(!link.starts_with(PER_BOOT_LINK_DIR), "{link}");
            assert!(links.insert(link), "{link} repeats");
        }
    }
}
