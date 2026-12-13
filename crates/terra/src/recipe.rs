//! A box's recipe: the YAML a person writes, parsed and validated into a [`Recipe`]

mod load;
pub(crate) mod resolve;
#[cfg(test)]
mod tests;
mod validate;
pub(crate) mod vars;
mod yaml_aliases;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use terra_runtime::component::AccessMode;
use validate::{validate, validate_env};
use vars::Vars;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Recipe {
    pub hw: Hw,
    pub components: Components,
    pub volumes: Vec<Volume>,
    /// Exported for both phases, `env_file:` merged on top (last wins).
    /// `BTreeMap` so the export order is deterministic.
    pub env: BTreeMap<String, String>,
    /// A dotenv-style file merged over `env:` - the file wins. `KEY=VAL`
    /// lines only, no space around the `=`.
    pub env_file: Option<PathBuf>,
    pub setup: Setup,
    pub workload: Workload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Components {
    pub memory_mib: u32,
}

impl Default for Components {
    fn default() -> Self {
        Self {
            memory_mib: terra_runtime::box_runtime::DEFAULT_COMPONENT_MEMORY_MIB,
        }
    }
}

impl Components {
    pub fn memory_limits(&self) -> Result<terra_runtime::box_runtime::ComponentMemoryLimits> {
        let component_bytes = usize::try_from(u64::from(self.memory_mib) << 20)
            .context("components.memory_mib is too large for this host")?;
        terra_runtime::box_runtime::ComponentMemoryLimits::new(component_bytes)
            .map_err(|error| anyhow::anyhow!("{error}"))
            .context("invalid components.memory_mib")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Hw {
    pub cpus: u8,
    pub mem_mib: u32,
    /// Sparse, so only what gets written costs.
    pub rootfs_mib: u32,
    /// Run boots attach the root image read-only; setup still writes it.
    pub rootfs_readonly: bool,
}

/// How long a volume's contents last.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VolumeLifetime {
    #[default]
    Box,
    /// Every boot starts from an empty filesystem.
    Boot,
}

impl Default for Hw {
    fn default() -> Self {
        Self {
            cpus: 2,
            mem_mib: 1024,
            rootfs_mib: 512,
            rootfs_readonly: false,
        }
    }
}

/// Under this the guest kernel dies part-way through boot, which reads as a
/// hang rather than an error - so a recipe naming less is refused here instead.
const MIN_MEM_MIB: u32 = 128;

const MAX_ENV_FILE_BYTES: u64 = 1 << 20;
pub(crate) const MAX_RECIPE_BYTES: u64 = 2 << 20;

/// A bounded scratch volume
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    /// Names the image file (`vol-<name>.img` under the box's state dir).
    /// Renaming starts a fresh image.
    pub name: String,
    /// Unset only on the `rootfs_overlay` volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<PathBuf>,
    /// The upper layer of an overlay over a read-only root, in place of a
    /// mount at `guest`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rootfs_overlay: bool,
    /// Writes past this fail with ENOSPC.
    pub size_mib: u32,
    #[serde(default)]
    pub lifetime: VolumeLifetime,
}

/// A share, written `HOST:GUEST:ro` or `HOST:GUEST:rw`.
#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    /// `.`, `~`, or a relative path resolves against the project directory
    pub host: PathBuf,
    pub guest: PathBuf,
    pub mode: MountMode,
}

/// Whether a mount lets the guest write its host directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    ReadOnly,
    ReadWrite,
}

impl std::fmt::Display for MountMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ReadOnly => "ro",
            Self::ReadWrite => "rw",
        })
    }
}

impl std::str::FromStr for MountMode {
    type Err = ();

    fn from_str(written: &str) -> Result<Self, ()> {
        match written {
            "ro" => Ok(Self::ReadOnly),
            "rw" => Ok(Self::ReadWrite),
            _ => Err(()),
        }
    }
}

impl From<MountMode> for AccessMode {
    fn from(mode: MountMode) -> Self {
        match mode {
            MountMode::ReadOnly => Self::ReadOnly,
            MountMode::ReadWrite => Self::ReadWrite,
        }
    }
}

const MOUNT_SPELLING: &str =
    "HOST:GUEST:ro or HOST:GUEST:rw with an absolute GUEST, e.g. ./src:/src:ro";

impl std::str::FromStr for Mount {
    type Err = String;

    /// Read from the right: the mode after the last `:`, the guest after the one
    /// before it, so a Windows host (`C:\src`) keeps its drive.
    fn from_str(written: &str) -> Result<Self, String> {
        let parsed = written.rsplit_once(':').and_then(|(rest, mode)| {
            let mode = mode.parse().ok()?;
            let (host, guest) = rest.rsplit_once(':')?;
            (!host.is_empty() && guest.starts_with('/')).then(|| Self {
                host: host.into(),
                guest: guest.into(),
                mode,
            })
        });
        parsed.ok_or_else(|| {
            format!(
                "mount '{}' is not {MOUNT_SPELLING}",
                crate::render::escape_printable(written)
            )
        })
    }
}

impl Serialize for Mount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (Some(host), Some(guest)) = (self.host.to_str(), self.guest.to_str()) else {
            return Err(serde::ser::Error::custom(
                "path contains invalid UTF-8 characters",
            ));
        };
        serializer.collect_str(&format_args!("{host}:{guest}:{}", self.mode))
    }
}

impl<'de> Deserialize<'de> for Mount {
    fn deserialize<D: serde::Deserializer<'de>>(written: D) -> Result<Self, D::Error> {
        struct MountText;
        impl serde::de::Visitor<'_> for MountText {
            type Value = Mount;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(formatter, "a mount written {MOUNT_SPELLING}")
            }

            fn visit_str<E: serde::de::Error>(self, written: &str) -> Result<Mount, E> {
                written.parse().map_err(E::custom)
            }
        }
        written.deserialize_str(MountText)
    }
}

pub(crate) fn mount_host_paths(mounts: &[Mount]) -> impl Iterator<Item = &PathBuf> {
    mounts.iter().map(|mount| &mount.host)
}

pub use terra_policy::config::{NetworkMode, StaticDnsRecord};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    pub enabled: bool,
    pub mode: NetworkMode,
    /// `HOST-or-IP-or-CIDR[:PORT]`, or `[v6]:port`. No port means any port.
    pub allow: Vec<String>,
    pub hosts: Vec<StaticDnsRecord>,
    /// Publish a guest listener on host loopback with `HOST[:GUEST][/tcp|/udp]`; TCP is the default.
    /// IPv4 is required; IPv6 loopback is best-effort.
    pub ports: Vec<String>,
}

impl From<&Network> for terra_policy::config::Network {
    fn from(network: &Network) -> Self {
        Self {
            mode: network.mode,
            allow: network.allow.clone(),
            hosts: network.hosts.clone(),
            host_addresses: Vec::new(),
        }
    }
}

impl Network {
    /// Host interface addresses join the policy so the broker refuses them without a rule.
    pub(crate) fn host_policy(&self) -> Result<terra_policy::config::Network> {
        Ok(terra_policy::config::Network {
            host_addresses: crate::sys::host_addresses()?,
            ..self.into()
        })
    }
}

impl Default for Network {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: NetworkMode::default(),
            allow: Vec::new(),
            hosts: Vec::new(),
            ports: Vec::new(),
        }
    }
}

/// What the isolated setup VM runs while preparing a fresh root filesystem.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Setup {
    pub run: Vec<String>,
    /// Where setup commands start, as an absolute guest path. Unset, `/`.
    pub workdir: Option<PathBuf>,
    pub mounts: Vec<Mount>,
    pub network: Network,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Workload {
    /// Where the workload and its lifecycle commands start, as an absolute
    /// guest path. Unset, the workload user's home (`/home/terri`).
    pub workdir: Option<PathBuf>,
    pub mounts: Vec<Mount>,
    pub network: Network,
    /// Every boot, before the workload.
    pub on_start: Vec<String>,
    pub pre_stop: Vec<String>,
    /// Background shell lines, restarted on failure for the box's lifetime.
    /// Exit 0 ends the daemon; anything else respawns after 1s.
    pub daemons: Vec<String>,
    /// Commands the workload user may run as root through `doas` (aliased to
    /// `sudo`). Empty grants nothing.
    pub sudo: Vec<String>,
    /// A shell command, like a daemon's. Unset, the workload is an interactive
    /// `/bin/sh`.
    pub run: Option<String>,
}

/// The project manifest: the project's boxes by name, committed with the code.
#[derive(Debug)]
pub struct Manifest {
    pub boxes: BTreeMap<String, ManifestBox>,
}

impl Manifest {
    pub(crate) fn join_box_names(&self) -> String {
        self.boxes.keys().cloned().collect::<Vec<_>>().join(", ")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestBox {
    #[serde(rename = "recipe")]
    pub recipe_path: String,
    #[serde(default, deserialize_with = "vars::deserialize_vars")]
    pub vars: Vars,
}

pub const MANIFEST_FILE: &str = "terra.yaml";

pub(crate) fn read_recipe_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    crate::sys::open_regular_file(path)
        .map(|file| file.take(MAX_RECIPE_BYTES + 1))?
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECIPE_BYTES {
        return Err(std::io::Error::other(format!(
            "recipe is larger than the {MAX_RECIPE_BYTES}-byte limit"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn open_regular_env_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, openat};
        use std::path::Component;

        if !path.is_absolute() {
            return Err(std::io::Error::other("env file is not an absolute path"));
        }
        let mut directory = std::fs::File::open("/")?;
        let mut components = path.components().peekable();
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                if component != Component::RootDir {
                    return Err(std::io::Error::other("env file is not an absolute path"));
                }
                continue;
            };
            let flags = if components.peek().is_some() {
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
            } else {
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC
            };
            let file =
                openat(&directory, name, flags, Mode::empty()).map_err(std::io::Error::from)?;
            if components.peek().is_some() {
                directory = file.into();
            } else {
                let file = std::fs::File::from(file);
                if !file.metadata()?.is_file() {
                    return Err(std::io::Error::other("expected a regular file"));
                }
                return Ok(file);
            }
        }
        Err(std::io::Error::other("expected a regular file"))
    }

    #[cfg(not(unix))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        #[cfg(windows)]
        if read_final_path(&file)? != path {
            return Err(std::io::Error::other("env file changed while opening it"));
        }
        Ok(file)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_final_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::{windows::ffi::OsStringExt as _, windows::io::AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    const PATH_CAPACITY: u32 = 32_768;
    let mut path = vec![0; PATH_CAPACITY as usize];
    // SAFETY: `path` is writable for its stated length and `file` stays open.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle().cast(),
            path.as_mut_ptr(),
            PATH_CAPACITY,
            0,
        )
    };
    if len == 0 || len >= PATH_CAPACITY {
        return Err(std::io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&path[..len as usize]).into())
}

/// The parser's message, which quotes the file, made safe for a terminal.
fn escape_parse_error(error: &impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(crate::render::escape_printable(&error.to_string()))
}

/// Read recipe text into `T`, as every reader of a recipe must: a check before
/// setup that read it differently could pass what the parse that applies it grants.
pub(crate) fn read_recipe_yaml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    yaml_aliases::refuse_oversized_expansion(text)
        .and_then(|()| yaml_serde::from_str(text))
        .map_err(|error| escape_parse_error(&error))
}

pub fn load_manifest(project_dir: &Path) -> Result<Option<Manifest>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ManifestFile {
        boxes: yaml_serde::Mapping,
    }
    let path = project_dir.join(MANIFEST_FILE);
    let text = match read_recipe_text(&path) {
        Ok(text) => text,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("reading {}", crate::render::escape_printable_path(&path))
            });
        }
    };
    let file: ManifestFile = read_recipe_yaml(&text).with_context(|| {
        format!(
            "failed to parse {}",
            crate::render::escape_printable_path(&path)
        )
    })?;
    let mut boxes = BTreeMap::new();
    for (name, entry) in file.boxes {
        let yaml_serde::Value::String(name) = vars::write_key_as_text(name) else {
            bail!(
                "{} names a box with a key that is not text; quote it",
                crate::render::escape_printable_path(&path)
            );
        };
        crate::name::validate_box_name(&name)
            .with_context(|| format!("in {}", crate::render::escape_printable_path(&path)))?;
        let entry = match entry.as_str() {
            Some(recipe_path) => ManifestBox {
                recipe_path: recipe_path.to_owned(),
                vars: Vars::new(),
            },
            None => yaml_serde::from_value(entry)
                .map_err(|error| escape_parse_error(&error))
                .with_context(|| {
                    format!(
                        "box '{name}' in {} is neither a recipe path nor \
                         {{recipe: PATH, vars: {{NAME: VALUE}}}}",
                        crate::render::escape_printable_path(&path)
                    )
                })?,
        };
        if !crate::recipe::resolve::is_path(&entry.recipe_path) {
            let reference = crate::render::escape_printable(&entry.recipe_path);
            bail!(
                "box '{name}' in {} points at '{reference}', which is not a recipe path \
                 (a reference is a path, e.g. ./{reference}.yaml)",
                crate::render::escape_printable_path(&path)
            );
        }
        let normalized = crate::name::normalize_box_name(&name);
        if boxes.insert(normalized.clone(), entry).is_some() {
            bail!(
                "{} names box '{normalized}' twice, spelled differently - box names are \
                 case-insensitive text, so keep one",
                crate::render::escape_printable_path(&path)
            );
        }
    }
    Ok(Some(Manifest { boxes }))
}

/// [`load_manifest`], degrading a broken manifest to "none" with a warning.
///
/// `terra.yaml` sits in the project root, which is exactly what a box shares,
/// so a guest can leave it unparseable - and every verb that only needs a *box*
/// would then refuse, taking `stop`, `rm` and `logs` away from the box that did
/// it.
#[must_use]
pub fn load_manifest_or_warn(project_dir: &Path) -> Option<Manifest> {
    match load_manifest(project_dir) {
        Ok(manifest) => manifest,
        Err(e) => {
            eprintln!(
                "terra: warning: {}\n\
                 terra: continuing without it - box names resolve from what is set up on \
                 disk; fix {MANIFEST_FILE} so `terra setup` can use its entries",
                crate::render::render_error(&e)
            );
            None
        }
    }
}

pub fn load_path(path: &Path, project_dir: &Path) -> Result<Recipe> {
    resolve_recipe_settings(read_recipe_file(path)?, project_dir)
}

fn read_recipe_file(path: &Path) -> Result<Recipe> {
    let text = read_recipe_text(path)
        .with_context(|| format!("reading {}", crate::render::escape_printable_path(path)))?;
    read_recipe_at(&text, path)
}

pub fn parse_recipe(text: &str, project_dir: &Path, source: &Path) -> Result<Recipe> {
    resolve_recipe_settings(read_recipe_at(text, source)?, project_dir)
}

fn read_recipe_at(text: &str, source: &Path) -> Result<Recipe> {
    read_recipe_yaml(text).with_context(|| {
        format!(
            "failed to parse YAML from {}",
            crate::render::escape_printable_path(source)
        )
    })
}

fn resolve_recipe_settings(mut recipe: Recipe, project_dir: &Path) -> Result<Recipe> {
    for mount in recipe
        .setup
        .mounts
        .iter_mut()
        .chain(&mut recipe.workload.mounts)
    {
        mount.host = resolve_recipe_path(&mount.host, project_dir)?;
    }
    if let Some(file) = &recipe.env_file {
        recipe.env_file = Some(resolve_recipe_path(file, project_dir)?);
    }
    normalize_guest_settings(&mut recipe)?;
    validate(&recipe)?;
    Ok(recipe)
}

fn normalize_guest_settings(recipe: &mut Recipe) -> Result<()> {
    if let Some(workdir) = recipe.setup.workdir.as_mut() {
        *workdir = normalize_guest_path(workdir).context("invalid setup.workdir")?;
    }
    if let Some(workdir) = recipe.workload.workdir.as_mut() {
        *workdir = normalize_guest_path(workdir).context("invalid workload.workdir")?;
    }
    for mount in recipe
        .setup
        .mounts
        .iter_mut()
        .chain(&mut recipe.workload.mounts)
    {
        mount.guest = normalize_guest_path(&mount.guest)?;
    }
    for volume in &mut recipe.volumes {
        if let Some(path) = &mut volume.guest {
            *path = normalize_guest_path(path)?;
        }
    }
    trim_sudo_commands(recipe);
    Ok(())
}

pub(crate) fn trim_sudo_commands(recipe: &mut Recipe) {
    for command in &mut recipe.workload.sudo {
        *command = command.trim().to_string();
    }
}

pub(crate) fn normalize_guest_path(path: &Path) -> Result<PathBuf> {
    let path = path.as_os_str().to_string_lossy();
    if !path.starts_with('/') {
        bail!(
            "guest path must be absolute: '{}'",
            crate::render::escape_printable(&path)
        );
    }
    if path.contains('\0') {
        bail!(
            "guest path '{}' cannot contain a NUL",
            crate::render::escape_printable(&path)
        );
    }
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            name => {
                if name.contains('\\') {
                    bail!(
                        "guest path '{}' contains a backslash",
                        crate::render::escape_printable(&path)
                    );
                }
                components.push(name);
            }
        }
    }
    Ok(PathBuf::from(format!("/{}", components.join("/"))))
}

/// `recipe` without the fields left at their default, at any depth, in the
/// recipe's field order.
pub(crate) fn to_value_without_defaults(
    recipe: &Recipe,
) -> Result<yaml_serde::Value, yaml_serde::Error> {
    let mut value = yaml_serde::to_value(recipe)?;
    drop_default_fields(&mut value, &yaml_serde::to_value(Recipe::default())?);
    Ok(value)
}

/// Unset a workdir written as the one it defaults to, so writing it out is no change.
pub(crate) fn clear_default_workdirs(recipe: &mut Recipe) {
    if recipe.setup.workdir.as_deref() == Some(Path::new("/")) {
        recipe.setup.workdir = None;
    }
    if recipe.workload.workdir.as_deref() == Some(Path::new(terra_protocol::WORKLOAD_HOME)) {
        recipe.workload.workdir = None;
    }
}

pub(crate) fn build_review_value(recipe: &Recipe) -> Result<yaml_serde::Value> {
    let mut defaults = yaml_serde::to_value(Recipe::default())?;
    if let yaml_serde::Value::Mapping(fields) = &mut defaults {
        fields.remove("hw");
        fields.remove("components");
        for phase in ["setup", "workload"] {
            if let Some(yaml_serde::Value::Mapping(phase_fields)) = fields.get_mut(phase) {
                phase_fields.remove("network");
            }
        }
    }
    let mut recipe = recipe.clone();
    normalize_guest_settings(&mut recipe)?;
    clear_default_workdirs(&mut recipe);
    let mut value = yaml_serde::to_value(&recipe)?;
    drop_default_fields(&mut value, &defaults);
    Ok(value)
}

// ponytail: entries of lists (mounts, volumes) are not pruned; a field added to
// one changes the setup digest of every recipe that lists it - prune per element type then.
fn drop_default_fields(value: &mut yaml_serde::Value, default: &yaml_serde::Value) {
    let (yaml_serde::Value::Mapping(fields), yaml_serde::Value::Mapping(defaults)) =
        (value, default)
    else {
        return;
    };
    fields.retain(|key, field| match defaults.get(key) {
        Some(default) if field == default => false,
        Some(default) => {
            drop_default_fields(field, default);
            true
        }
        None => true,
    });
}

/// Merge `env_file:` over `env:` - the file wins - warning on a name set in
/// both.
pub(crate) fn merge_env_file(recipe: &mut Recipe) -> Result<()> {
    let Some(path) = recipe.env_file.as_ref() else {
        return Ok(());
    };
    let mut text = String::new();
    open_regular_env_file(path)
        .with_context(|| {
            format!(
                "opening env file {}",
                crate::render::escape_printable_path(path)
            )
        })?
        .take(MAX_ENV_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| {
            format!(
                "reading env file {}",
                crate::render::escape_printable_path(path)
            )
        })?;
    anyhow::ensure!(
        text.len() as u64 <= MAX_ENV_FILE_BYTES,
        "env file {} is larger than the {MAX_ENV_FILE_BYTES}-byte limit",
        crate::render::escape_printable_path(path)
    );
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .with_context(|| format!("invalid env file line {} (want KEY=VAL)", index + 1))?;
        // Only a value the merge actually changes is worth a word: the same
        // name set to the same thing in both is a recipe stating what the
        // dotenv already says, not an override anyone loses.
        if recipe
            .env
            .get(k)
            .is_some_and(|from_recipe| from_recipe != v)
        {
            eprintln!(
                "terra: warning: env variable '{}' is set in both env: and \
                 env_file: {} - the env_file wins",
                crate::render::escape_printable(k),
                crate::render::escape_printable_path(path)
            );
        }
        recipe.env.insert(k.to_string(), v.to_string());
    }
    validate_env(&recipe.env)
}

pub(crate) fn resolve_env_file(recipe: &mut Recipe) -> Result<()> {
    let Some(path) = recipe.env_file.as_ref() else {
        return Ok(());
    };
    recipe.env_file = Some(std::fs::canonicalize(path).with_context(|| {
        format!(
            "resolving env file {}",
            crate::render::escape_printable_path(path)
        )
    })?);
    Ok(())
}

/// Where a path written in a recipe or a `terra.yaml` lands: `~` expanded, then
/// made absolute against `source_dir` - the directory that file belongs to,
/// never the shell's (see [`resolve`]). The one spelling of the
/// rule, so a `workload.mounts[].host`, an `env_file:` and a manifest reference cannot
/// resolve three different ways.
pub(crate) fn resolve_recipe_path(p: &Path, source_dir: &Path) -> Result<PathBuf> {
    crate::sys::resolve_absolute_path(&expand_tilde(p)?, source_dir)
}

pub(crate) fn expand_tilde(p: &Path) -> Result<PathBuf> {
    if let Ok(rest) = p.strip_prefix("~") {
        return Ok(crate::sys::resolve_home_dir()?.join(rest));
    }
    // `~alice/data` is the shell's expansion, not a path terra can resolve -
    // and it is not the current user's `~` either. Left alone it joins onto the
    // project directory and fails much later as a missing `./~alice/data`.
    if let Some(std::path::Component::Normal(first)) = p.components().next()
        && first.to_string_lossy().starts_with('~')
    {
        bail!(
            "path '{}' names another user's home with '~', which terra does not expand \
             - write the absolute path (only a leading '~/' is expanded)",
            crate::render::escape_printable_path(p)
        );
    }
    Ok(p.to_path_buf())
}
