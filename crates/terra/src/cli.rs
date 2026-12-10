//! The command line, as clap types. `examples/gen-docs.rs` (`make man`) renders
//! the man pages from these, so this is the single source of truth.

use clap::{Args, CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use terra_protocol::DEFAULT_STOP_GRACE_SECS;

#[derive(Parser, Debug)]
#[command(
    name = "terra",
    version = env!("TERRA_VERSION"),
    about = "Launch isolated microVMs for AI agents",
    long_about = "Launch isolated microVMs for AI agents.\n\n\
                  The box comes first, always: `terra [BOX]` starts it, or attaches if \
                  it is already up. A verb after the box names one operation on it \
                  instead - `terra dev stop`, `terra dev sync :/etc/x .` - and every verb \
                  defaults to this directory's only box. With a box already up and \
                  neither a terminal to attach from nor `-d`, terra exits 125.\n\n\
                  Native sandboxes with built-in policies always isolate the VM and network broker.",
    after_long_help = "EXAMPLES:\n    \
                       terra dev                   Start this directory's box `dev`, or attach\n    \
                       terra dev exec -- ls        Run a command in the running box\n    \
                       terra ./example.yaml setup  Set up a box from a recipe (no terra.yaml)\n    \
                       terra dev logs -f           Follow the box's log"
)]
pub struct Cli {
    /// Box name. Default: this directory's only box.
    #[arg(value_name = "BOX")]
    pub name: Option<String>,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
    #[command(flatten)]
    pub boot: BootArgs,
    /// The project directory whose boxes to address (default: the current one;
    /// `prune` covers every project).
    #[arg(long, value_name = "DIR", global = true)]
    pub project: Option<PathBuf>,
}

impl Cli {
    #[must_use]
    fn has_boot_flags(&self) -> bool {
        let BootArgs {
            root,
            detach,
            foreground,
            agent,
        } = &self.boot;
        *root || *detach || *foreground || agent.agent_timeout.is_some()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let Some(cmd) = &self.cmd else {
            return Ok(());
        };
        let verb = cmd.verb();
        let boot_hint = if cmd.takes_the_box() {
            format!(
                "or run the box first (`terra {box_name} -d`) and then `terra {box_name} {verb}`",
                box_name = self.name.as_deref().unwrap_or("<box>"),
            )
        } else {
            format!("or run `terra {verb}` without a box")
        };
        anyhow::ensure!(
            !self.has_boot_flags(),
            "the boot flags shape a boot, and `{verb}` is not one - drop them, {boot_hint}",
        );
        anyhow::ensure!(
            cmd.takes_the_box() || self.name.is_none(),
            "`{verb}` takes no box before it - write `terra {verb}`",
        );
        anyhow::ensure!(
            !(matches!(cmd, Cmd::Ls(LsArgs { all: true, .. })) && self.project.is_some()),
            "`ls --all` lists every project - drop --project, or drop --all to list that project's boxes",
        );
        Ok(())
    }
}

/// The box-first fix for a verb-first spelling like `terra stop dev` or `terra stop dev -t 5`.
fn build_reversal_hint(typed: &[String]) -> Option<String> {
    let command = Cli::command();
    let (verb_idx, verb) = typed
        .iter()
        .enumerate()
        .find_map(|(i, arg)| command.find_subcommand(arg).map(|sub| (i, sub.get_name())))?;

    for (idx, arg) in typed.iter().enumerate() {
        if idx <= verb_idx
            || arg.starts_with('-')
            || crate::recipe::resolve::BoxArg::parse(arg).is_err()
        {
            continue;
        }
        let mut fixed = Vec::with_capacity(typed.len() + 1);
        fixed.push("terra");
        for prev in &typed[..verb_idx] {
            fixed.push(prev.as_str());
        }
        fixed.push(arg.as_str());
        fixed.push(verb);
        for (i, rem) in typed.iter().enumerate().skip(verb_idx + 1) {
            if i != idx {
                fixed.push(rem.as_str());
            }
        }
        if Cli::try_parse_from(&fixed).is_ok_and(|c| c.validate().is_ok()) {
            return Some(format!(
                "terra: the box comes before the verb - `{}`",
                fixed.join(" ")
            ));
        }
    }
    None
}

#[must_use]
pub fn parse_or_exit() -> Cli {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(reported) => {
            let typed: Vec<String> = std::env::args_os()
                .skip(1)
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let Some(hint) = build_reversal_hint(&typed) else {
                reported.exit()
            };
            let _ = reported.print();
            eprintln!("{hint}");
            std::process::exit(2)
        }
    };
    if let Err(refused) = cli.validate() {
        Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, refused)
            .exit()
    }
    cli
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Set up a box for this directory: read a recipe, apply it, build the guest
    /// filesystem, and run `setup.run`. Safe to run again.
    ///
    /// A changed recipe rebuilds the root filesystem and reruns setup,
    /// keeping volumes. A change only to run-time fields, such as
    /// `workload.run` or `workload.daemons`, applies without a rebuild; comments,
    /// formatting and a field written with its default value are not changes.
    ///
    /// Setup checks host targets in `setup.mounts` when it creates or rebuilds
    /// the root filesystem. A dry run checks those targets when it would build.
    ///
    /// With a readable `terra.yaml`, a box name applies its entry there and a recipe
    /// path is refused. Without one, a recipe path names the box by its file stem, and a
    /// box name reuses its applied recipe; pass the path again to apply file edits.
    #[command(after_long_help = "EXAMPLES:\n    \
                           terra dev setup              Apply the box's terra.yaml entry\n    \
                           terra ./example.yaml setup   Apply a recipe file, without a terra.yaml")]
    Setup(SetupArgs),
    /// Run a command in a running box, on a terminal of its own - a second
    /// process beside the workload, not a second view of it.
    ///
    /// Runs as whoever the workload runs as; `--root` runs it as root instead.
    /// That is the difference from a `workload.sudo` entry, which hands the same power
    /// to the workload permanently.
    ///
    /// Its exit status is this command's.
    Exec(ExecArgs),
    /// Synchronize files and directories between the host and a running box.
    ///
    /// The guest endpoint is prefixed with `box:` or `:` (e.g. `box:/app/` or `:/app/`).
    /// Exactly one endpoint must be a guest endpoint.
    #[command(after_long_help = "EXAMPLES:\n    \
                           terra dev sync ./src/ box:/app/           Sync host ./src/ into guest /app/\n    \
                           terra dev sync box:/app/output/ ./output/ Sync guest output into host\n    \
                           terra dev sync --delete ./src/ :/app/     Sync and delete destination extras\n    \
                           terra dev sync --checksum ./src/ :/app/   Compare file contents using SHA-256\n    \
                           terra dev sync --dry-run ./src/ :/app/    Preview planned transfers and deletions")]
    Sync(SyncArgs),
    /// Show a box's host diagnostics, trimmed to the newest as it grows. `--diagnostics` shows guest VM
    /// diagnostics instead; both are replayed after a failed boot. The workload's
    /// terminal goes to the session - attach to the box to see it live.
    Logs(LogsArgs),
    /// List the clients attached to the box's session: the ids `terra <box>
    /// detach` takes, and the terminal size each one reported. The shared
    /// view fits the tightest client, so one that stopped reading keeps it
    /// small until it is detached.
    Sessions(SessionsArgs),
    /// Drop one attached client of the box's session - or every one of them.
    /// The client's connection is closed and its terminal restored, as if the
    /// detach key had been pressed.
    Detach(DetachArgs),
    /// Print the box's applied recipe, or the recipe that would be applied to
    /// a new box or, in a project without `terra.yaml`, to a recipe path.
    ///
    /// For review only. Workload mount and `env_file` paths resolve on this
    /// machine. Setup mount declarations are printed without checking their
    /// host targets. `env:` values are hidden unless `--with-env-values` is set.
    Show(ShowArgs),
    /// List this directory's boxes and what state each is in - or, with
    /// `--all`, every box on this machine.
    #[command(
        alias = "ps",
        after_long_help = "EXAMPLES:\n    \
                           terra ls --state running --quiet         Print running box names\n    \
                           terra ls --state needs_setup,not_created Find boxes that need setup\n    \
                           terra ls --all --state running --json    Inspect running boxes across projects"
    )]
    Ls(LsArgs),
    /// Stop a running box: the guest runs `pre_stop`, then the VM exits.
    Stop(StopArgs),
    /// The box's storage - its guest filesystem and volume images.
    Storage(StorageArgs),
    /// Throw a box away: its guest filesystem, volumes, logs and sockets. The
    /// recipe is kept, so `terra <box> setup` can build it again from scratch.
    Rm(RmArgs),
    /// Remove every box whose project directory is gone, with its guest
    /// filesystem, volumes, logs, sockets and recipe.
    ///
    /// A box is gone when it is not running and its project path no longer
    /// leads to a directory: the project moved or was deleted, or it sits below
    /// the mount point of a drive that is not mounted. A path terra cannot read
    /// is kept. `terra ls --all --state gone` lists them first; `--project DIR`
    /// limits prune to DIR.
    Prune(PruneArgs),
    /// Output shell completion code for the specified shell.
    #[command(after_long_help = "EXAMPLES:\n    \
                                 source <(terra completions bash)\n    \
                                 eval \"$(terra completions zsh)\"")]
    Completions(CompletionsArgs),
}

impl Cmd {
    fn verb(&self) -> &'static str {
        match self {
            Self::Setup(_) => "setup",
            Self::Exec(_) => "exec",
            Self::Sync(_) => "sync",
            Self::Logs(_) => "logs",
            Self::Sessions(_) => "sessions",
            Self::Detach(_) => "detach",
            Self::Show(_) => "show",
            Self::Ls(_) => "ls",
            Self::Stop(_) => "stop",
            Self::Storage(_) => "storage",
            Self::Rm(_) => "rm",
            Self::Prune(_) => "prune",
            Self::Completions(_) => "completions",
        }
    }

    /// Whether `terra <box> <verb>` means anything for this verb.
    #[must_use]
    fn takes_the_box(&self) -> bool {
        match self {
            Cmd::Setup(_)
            | Cmd::Exec(_)
            | Cmd::Sync(_)
            | Cmd::Logs(_)
            | Cmd::Sessions(_)
            | Cmd::Detach(_)
            | Cmd::Show(_)
            | Cmd::Stop(_)
            | Cmd::Storage(_)
            | Cmd::Rm(_) => true,
            Cmd::Ls(_) | Cmd::Prune(_) | Cmd::Completions(_) => false,
        }
    }
}

const TRUST_RECIPE_HELP: &str = "Apply the recipe without asking, even when a guest could have \
     written it. Required when there is no terminal to ask on.";

#[derive(Args, Debug)]
pub struct SetupArgs {
    #[arg(long, help = TRUST_RECIPE_HELP)]
    pub trust_recipe: bool,
    /// Rebuild the guest filesystem even when the recipe is unchanged, and
    /// remove the volume images the recipe no longer names.
    ///
    /// Use after changing files setup consumes or retargeting a setup mount
    /// source symlink.
    #[arg(long)]
    pub rebuild: bool,
    /// Run every refusal this setup would raise and stop before it changes
    /// anything: nothing is applied, no filesystem is built, no setup command runs.
    ///
    /// Exits 0 if the setup would go through, non-zero with the refusal if it
    /// would not - so a CI step is `terra <box> setup --dry-run`. The other two
    /// flags decide what a setup *does*, which is the half this skips, so
    /// neither can be written alongside it.
    #[arg(long, conflicts_with_all = ["rebuild", "trust_recipe"])]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// Print the `env:` values too, instead of a placeholder. They are secrets
    /// often enough to be worth asking for: this output is made to be
    /// redirected to a file or pasted into a bug report.
    #[arg(long)]
    pub with_env_values: bool,
    /// Output machine-readable JSON instead of YAML.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ExecArgs {
    /// Run as root instead of the workload's own user.
    #[arg(long)]
    pub root: bool,
    /// Give the command a terminal even when terra was not started at one -
    /// for a script driving something that only works on a PTY.
    #[arg(short = 't', long, conflicts_with = "no_tty")]
    pub tty: bool,
    /// Give the command pipes even when terra was started at a terminal, so
    /// its output is exactly what a redirect would capture.
    #[arg(short = 'T', long)]
    pub no_tty: bool,
    /// Working directory inside the box.
    #[arg(short = 'w', long, value_name = "DIR")]
    pub workdir: Option<String>,
    /// Environment variables for the command (KEY=VALUE, or KEY to inherit from the host).
    #[arg(short = 'e', long = "env", value_name = "KEY[=VALUE]")]
    pub env: Vec<String>,
    #[command(flatten)]
    pub agent: AgentTimeoutArg,
    /// The command to run, after `--`. argv is passed literally to the guest
    /// exec, so use `-- sh -c '…'` for a shell line.
    #[arg(last = true, required = true, value_name = "CMD")]
    pub command: Vec<String>,
}

impl ExecArgs {
    /// Whether the command gets a PTY.
    #[must_use]
    pub fn wants_a_terminal(&self, is_at_a_terminal: bool) -> bool {
        (is_at_a_terminal || self.tty) && !self.no_tty
    }
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// Source path. Prefix with 'box:' or ':' for the guest endpoint.
    pub src: String,
    /// Destination path. Prefix with 'box:' or ':' for the guest endpoint.
    pub dst: String,
    /// Remove destination entries that do not exist on the source (directories only).
    #[arg(long)]
    pub delete: bool,
    /// Compare file contents by SHA-256 digest instead of size and timestamp.
    #[arg(long)]
    pub checksum: bool,
    /// Preview transfers and deletions; downloads create temporary name probes.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub agent: AgentTimeoutArg,
}

/// `--agent-timeout`, one definition for the verbs that dial the live agent
/// (`exec`, `sync`).
#[derive(Args, Debug)]
pub struct AgentTimeoutArg {
    /// Give up after this many seconds if the agent has not answered yet.
    /// Bounds the client connection wait, never hooks or command runtime.
    /// Default: wait while the box runs. New VMs separately require guest
    /// agent readiness within 60 seconds.
    #[arg(long, value_name = "SECS")]
    pub agent_timeout: Option<u64>,
}

const STOP_TEARDOWN_ALLOWANCE_SECS: u64 = 35;
pub(crate) const DEFAULT_STOP_TIMEOUT_SECS: u64 =
    DEFAULT_STOP_GRACE_SECS + STOP_TEARDOWN_ALLOWANCE_SECS;

#[derive(Args, Debug)]
pub struct StopArgs {
    /// How long to wait in seconds for the guest to shut down before the
    /// VM is killed.
    #[arg(short = 't', long = "timeout", value_name = "SECS", default_value_t = DEFAULT_STOP_TIMEOUT_SECS)]
    pub timeout: u64,
}

#[derive(Args, Debug)]
pub struct RmArgs {
    /// Remove the recipe too, leaving nothing of the box at all.
    #[arg(long)]
    pub purge: bool,
    /// Remove it even while a VM is running: a graceful stop is asked for
    /// first, but the box is removed either way.
    #[arg(long)]
    pub force: bool,
    /// How long to wait in seconds for that graceful stop. Only means anything
    /// with `--force`, so clap refuses it on its own.
    #[arg(short = 't', long = "timeout", value_name = "SECS", default_value_t = DEFAULT_STOP_TIMEOUT_SECS, requires = "force")]
    pub timeout: u64,
}

#[derive(Args, Debug)]
pub struct PruneArgs {
    /// Remove them without asking; required when there is no terminal to ask on.
    /// Unattended, a box whose project sits below an unmounted drive's mount
    /// point goes too.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct StorageArgs {
    #[command(subcommand)]
    pub cmd: StorageCmd,
}

#[derive(Args, Debug, Default)]
pub struct StorageShowArgs {
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum StorageCmd {
    /// List the box's images: what each is sized to, what it costs on disk,
    /// and which the recipe no longer names.
    Show(StorageShowArgs),
    /// Write the box's applied recipe and images to one file, to be imported on
    /// another machine.
    ///
    /// The recipe's inline `env:` values travel with it; its `env_file` does
    /// not. The box must be set up, and must not be running.
    Export(StorageFileArgs),
    /// Restore an exported recipe and images into a stopped or new box.
    /// Import leaves the box stopped. Run `terra <box>` to start it.
    ///
    /// The recipe is applied like any other from outside the project: it is put
    /// to you first.
    Import(StorageImportArgs),
    /// Remove the volume images the recipe no longer names. Their data goes
    /// with them.
    Prune,
}

#[derive(Args, Debug)]
pub struct StorageImportArgs {
    #[command(flatten)]
    pub file: StorageFileArgs,
    #[arg(long, help = TRUST_RECIPE_HELP)]
    pub trust_recipe: bool,
}

#[derive(Args, Debug)]
pub struct StorageFileArgs {
    /// The artifact's path on the host.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
}

#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct LsArgs {
    /// Every box on this machine instead, each with the directory it belongs
    /// to.
    #[arg(long)]
    pub all: bool,
    /// Include only these states; repeat or separate with commas to match any.
    #[arg(
        long = "state",
        value_enum,
        value_delimiter = ',',
        value_name = "STATE"
    )]
    pub states: Vec<crate::state::BoxState>,
    /// Print only box names, one per line. With --all, names may repeat across projects.
    #[arg(short, long, conflicts_with_all = ["json", "tsv"])]
    pub quiet: bool,
    /// One box per line - state, name, directory, files - separated by tabs,
    /// with no prose around them. This is the format scripts may rely on; the
    /// human listing is prose and may change.
    #[arg(long, conflicts_with = "json")]
    pub tsv: bool,
    /// Output machine-readable JSON array of boxes.
    #[arg(long, conflicts_with = "tsv")]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// Follow the log as it grows.
    #[arg(short, long)]
    pub follow: bool,
    /// Number of lines of history from the end of the log to print before
    /// following.
    #[arg(short = 'n', long = "tail", value_name = "LINES")]
    pub tail: Option<usize>,
    /// Show guest VM diagnostics instead of Terra's host log.
    #[arg(long)]
    pub diagnostics: bool,
}

#[derive(Args, Debug)]
pub struct SessionsArgs {
    /// Output machine-readable JSON array of sessions.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub agent: AgentTimeoutArg,
}

#[derive(Args, Debug)]
pub struct DetachArgs {
    /// The client id `terra <box> sessions` printed.
    #[arg(
        value_name = "ID",
        required_unless_present = "all",
        conflicts_with = "all"
    )]
    pub id: Option<u64>,
    /// Detach every attached client instead of one by id.
    #[arg(long)]
    pub all: bool,
    #[command(flatten)]
    pub agent: AgentTimeoutArg,
}

#[derive(Args, Debug)]
pub struct BootArgs {
    /// Run the workload as root instead of the default `terri` (uid 1000).
    #[arg(long)]
    pub root: bool,

    /// Run headless after the guest agent becomes ready, before `workload.on_start`
    /// commands finish. Boot fails if the agent is not ready within 60 seconds.
    #[arg(short = 'd', long)]
    pub detach: bool,

    /// Run the VM in the foreground - for a service manager
    /// (systemd), which wants the VM as its own child and has no terminal to
    /// join.
    #[arg(long, conflicts_with = "detach")]
    pub foreground: bool,

    #[command(flatten)]
    pub agent: AgentTimeoutArg,
}

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Target shell for completions.
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::name;
    use clap::{CommandFactory, Parser};
    use std::assert_matches;
    use std::path::Path;

    #[test]
    fn bare_invocation_is_start() {
        let bare = Cli::parse_from(["terra"]);
        assert!(bare.cmd.is_none());
        assert!(bare.name.is_none());

        let named = Cli::parse_from(["terra", "example", "-d"]);
        assert!(named.cmd.is_none());
        assert_eq!(named.name.as_deref(), Some("example"));
        assert!(named.boot.detach);

        assert_matches!(
            Cli::parse_from(["terra", "example", "setup"]).cmd,
            Some(Cmd::Setup(_))
        );
        let Some(Cmd::Rm(rm_args)) = Cli::parse_from(["terra", "rm", "--purge"]).cmd else {
            panic!("expected rm")
        };
        assert!(rm_args.purge);
    }

    /// The box comes first and the verb second, and every verb that addresses
    /// one takes the same default - this directory's only box - so the name is
    /// read in exactly one place whatever follows it.
    #[test]
    fn the_box_comes_before_the_verb_and_is_always_optional() {
        for (argv, name) in [
            (vec!["terra", "dev", "stop"], Some("dev")),
            (vec!["terra", "stop"], None),
            (vec!["terra", "dev", "logs", "-f"], Some("dev")),
            (vec!["terra", "logs"], None),
            (vec!["terra", "dev", "sessions"], Some("dev")),
            (vec!["terra", "sessions"], None),
            (vec!["terra", "dev", "detach", "3"], Some("dev")),
            (vec!["terra", "detach", "3"], None),
            (vec!["terra", "detach", "--all"], None),
            (vec!["terra", "dev", "sync", ":/etc/x", "."], Some("dev")),
            (vec!["terra", "sync", "./a", ":/tmp/a"], None),
            (vec!["terra", "dev", "exec", "--", "ls"], Some("dev")),
            (vec!["terra", "dev", "show"], Some("dev")),
            (vec!["terra", "dev", "rm", "--purge"], Some("dev")),
            // `setup` is no exception any more: it used to be the one verb
            // spelled the other way round, which put two orders in one CLI.
            (vec!["terra", "dev", "setup"], Some("dev")),
            (vec!["terra", "setup"], None),
            // …and its box may be a recipe path, which is why it looked like it
            // needed a positional of its own.
            (
                vec!["terra", "./example.yaml", "setup"],
                Some("./example.yaml"),
            ),
        ] {
            let cli = Cli::parse_from(&argv);
            assert_eq!(cli.name.as_deref(), name, "{argv:?}");
            assert!(cli.cmd.is_some(), "{argv:?}");
            assert!(cli.validate().is_ok(), "{argv:?}");
        }
        // The verb-first spelling every other container tool uses is gone: the
        // box would be read as an argument of the verb, so it is an error and
        // not a box quietly addressed by the wrong name.
        for reversed in [
            &["stop", "dev"][..],
            &["logs", "dev"],
            &["show", "dev"],
            &["setup", "dev"],
            &["setup", "./example.yaml"],
        ] {
            let argv: Vec<&str> = std::iter::once("terra")
                .chain(reversed.iter().copied())
                .collect();
            assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
        }
    }

    /// …and that error is clap's "unexpected argument", which names neither the
    /// mistake nor the fix - so the reversal is named beside it. This is the
    /// spelling every other container tool takes, which makes it the first
    /// thing anyone types.
    ///
    /// The hint is offered only for verbs whose bare form cannot consume the
    /// box word as an argument.
    #[test]
    fn the_reversed_spelling_is_named_rather_than_left_to_clap() {
        let command = Cli::command();
        for sub in command.get_subcommands() {
            let word = sub.get_name();
            // A verb needing arguments cannot be parsed bare - and so can never
            // reach the hint at all; the loop below is what pins those.
            let Ok(Some(cmd)) = Cli::try_parse_from(["terra", word]).map(|c| c.cmd) else {
                continue;
            };
            if !cmd.takes_the_box() {
                let typed = [word.to_string(), "dev".to_string()];
                assert_eq!(build_reversal_hint(&typed), None, "`terra {word} dev`");
                continue;
            }
            if sub.get_positionals().count() > 0 {
                continue;
            }
            assert!(Cli::try_parse_from(["terra", word, "dev"]).is_err());
            let hint = build_reversal_hint(&[word.to_string(), "dev".to_string()])
                .unwrap_or_else(|| panic!("`terra {word} dev` goes unexplained"));
            assert!(hint.contains(&format!("terra dev {word}")), "{hint}");
        }

        // …and a verb with a positional of its own is never guessed at: the
        // word could be something the verb wanted.
        for sub in command
            .get_subcommands()
            .filter(|s| s.get_positionals().count() > 0)
        {
            let typed = [sub.get_name().to_string(), "dev".to_string()];
            assert_eq!(build_reversal_hint(&typed), None, "{}", sub.get_name());
        }

        // A recipe path is a box argument too - and `terra setup ./ci.yaml` is
        // the spelling every doc carried before the box came first, so it is
        // the one people still have in their fingers and their CI scripts.
        let hint = build_reversal_hint(&["setup".to_string(), "./ci.yaml".to_string()])
            .expect("the old setup spelling goes unexplained");
        assert!(hint.contains("terra ./ci.yaml setup"), "{hint}");

        // With flags or command arguments, the reversal hint still identifies the box.
        for (reversed, expected) in [
            (vec!["stop", "dev", "-t", "5"], "terra dev stop -t 5"),
            (vec!["logs", "dev", "-f"], "terra dev logs -f"),
            (vec!["rm", "dev", "--purge"], "terra dev rm --purge"),
            (vec!["exec", "dev", "--", "ls"], "terra dev exec -- ls"),
        ] {
            let typed: Vec<String> = reversed.iter().map(|w| (*w).to_string()).collect();
            let hint = build_reversal_hint(&typed)
                .unwrap_or_else(|| panic!("`terra {}` goes unexplained", reversed.join(" ")));
            assert!(hint.contains(expected), "{hint}");
        }

        // Nothing else is guessed at.
        for quiet in [
            &["stop"][..],          // no word to be the box
            &["exec", "dev"],       // missing command after --
            &["stop", "not a box"], // nothing a box could be called
            &["nonsense", "dev"],   // not a terra command
        ] {
            let typed: Vec<String> = quiet.iter().map(|w| (*w).to_string()).collect();
            assert_eq!(build_reversal_hint(&typed), None, "{quiet:?}");
        }
    }

    /// `--project` is one global flag rather than a copy per verb, so it can be
    /// written on either side of the verb and is read once.
    #[test]
    fn the_project_flag_is_global() {
        for argv in [
            vec!["terra", "--project", "/p", "dev", "stop"],
            vec!["terra", "dev", "stop", "--project", "/p"],
            vec!["terra", "--project", "/p"],
        ] {
            let cli = Cli::parse_from(&argv);
            assert_eq!(cli.project.as_deref(), Some(Path::new("/p")), "{argv:?}");
        }
    }

    /// The boot flags shape a boot, and a verb is not one. clap's
    /// `args_conflicts_with_subcommands` used to say so, but it also forbids the
    /// box a verb now needs, so [`Cli::validate`] says it instead. Without this the
    /// flag is silently dropped, which is the failure `cmd::start::plan` refuses on
    /// its own side once a box is already up.
    #[test]
    fn a_boot_flag_with_a_verb_is_refused_not_dropped() {
        for argv in [
            vec!["terra", "dev", "-d", "stop"],
            vec!["terra", "--root", "exec", "--", "ls"],
            vec!["terra", "dev", "--foreground", "logs"],
            vec!["terra", "--root", "ls"],
        ] {
            let cli = Cli::parse_from(&argv);
            let err = cli
                .validate()
                .expect_err("a boot flag was accepted alongside a verb")
                .to_string();
            assert!(err.contains("boot flags"), "{argv:?}: {err}");
            if argv.len() == 3 && argv[1] == "--root" && argv[2] == "ls" {
                assert!(err.contains("terra ls"), "{argv:?}: {err}");
                assert!(!err.contains("terra <box> ls"), "{argv:?}: {err}");
            }
        }
        // …and the bare form still takes every one of them.
        assert!(Cli::parse_from(["terra", "dev", "-d"]).validate().is_ok());
        assert!(
            Cli::parse_from(["terra", "dev", "--root", "--foreground"])
                .validate()
                .is_ok()
        );
    }

    const VERBS_WITHOUT_A_BOX: [&str; 3] = ["ls", "prune", "completions"];

    /// The web command reference titles a verb `terra [BOX] <verb>` unless its
    /// own copy of the box-less verbs names it, so that copy must match terra's.
    #[test]
    fn the_web_command_reference_knows_the_verbs_without_a_box() {
        let script = include_str!("../../../web/scripts/generate-command-reference.mjs");
        let list = script
            .lines()
            .find_map(|line| line.strip_prefix("const VERBS_WITHOUT_A_BOX = ["))
            .and_then(|rest| rest.strip_suffix("];"))
            .expect("the generator has no one-line VERBS_WITHOUT_A_BOX");
        let verbs: Vec<&str> = list
            .split(',')
            .map(|word| word.trim().trim_matches('\''))
            .collect();
        assert_eq!(verbs, VERBS_WITHOUT_A_BOX);
    }

    /// Commands without a box reject a preceding name with the working spelling.
    #[test]
    fn ls_prune_and_completions_take_no_box() {
        let err = Cli::parse_from(["terra", "dev", "ls"])
            .validate()
            .expect_err("`ls` takes no box")
            .to_string();
        assert!(err.contains("terra ls"), "{err}");
        assert!(Cli::parse_from(["terra", "ls", "--all"]).validate().is_ok());

        let err = Cli::parse_from(["terra", "dev", "completions", "bash"])
            .validate()
            .expect_err("`completions` takes no box")
            .to_string();
        assert!(err.contains("terra completions"), "{err}");

        let err = Cli::parse_from(["terra", "dev", "prune"])
            .validate()
            .expect_err("`prune` takes no box")
            .to_string();
        assert!(err.contains("terra prune"), "{err}");
        let scoped = Cli::parse_from(["terra", "--project", "/p", "prune"]);
        assert!(scoped.validate().is_ok());
        let unscoped = Cli::parse_from(["terra", "--project", "/p", "ls", "--all"]);
        assert!(unscoped.validate().is_err(), "--all would ignore --project");

        let parsed = Cli::parse_from(["terra", "completions", "bash"]);
        assert!(parsed.validate().is_ok());
        let Some(Cmd::Completions(args)) = parsed.cmd else {
            panic!("expected completions");
        };
        assert_eq!(args.shell, clap_complete::Shell::Bash);

        // Both ways, off the verbs themselves: a new verb that quietly took no
        // box fails here rather than reading a box name nobody meant.
        for sub in Cli::command().get_subcommands() {
            let word = sub.get_name();
            let Ok(Some(cmd)) = Cli::try_parse_from(["terra", word]).map(|c| c.cmd) else {
                continue; // a verb with required arguments cannot be parsed bare
            };
            assert_eq!(
                cmd.takes_the_box(),
                !VERBS_WITHOUT_A_BOX.contains(&word),
                "'{word}' disagrees with taking no box"
            );
        }
    }

    /// `terra <box>` puts box names and subcommands in one namespace, so
    /// terra's own words are reserved: a box named `logs` would be shadowed by
    /// the log viewer, silently for as long as nobody typed its name bare.
    /// [`name::RESERVED_NAMES`] and the real subcommand list are pinned to
    /// each other here, so a new subcommand fails this test until it is
    /// reserved too.
    #[test]
    fn every_terra_word_is_a_reserved_name_and_vice_versa() {
        let words: Vec<String> = Cli::command()
            .get_subcommands()
            .flat_map(|s| {
                std::iter::once(s.get_name().to_string())
                    .chain(s.get_all_aliases().map(String::from))
            })
            .chain(["help".to_string()])
            .collect();
        for word in &words {
            assert!(
                name::validate_box_name(word).is_err(),
                "'{word}' is a terra word and must not name a box"
            );
            assert!(
                name::RESERVED_NAMES.contains(&word.as_str()),
                "'{word}' is missing from RESERVED_NAMES"
            );
        }
        for reserved in name::RESERVED_NAMES {
            assert!(
                words.iter().any(|w| w == reserved),
                "'{reserved}' is reserved but is no longer a terra word"
            );
        }
    }

    /// Every "look here" line prints [`crate::state::BoxRef::logs_command`],
    /// and a hint is only worth printing if it is a command that runs - so the
    /// spelling is parsed back here rather than trusted. It used to be written
    /// out at each site as `terra logs <box>`, which is the verb-first spelling
    /// clap refuses: three messages prescribing a usage error, and a fourth
    /// naming no box at all, which resolves only in a directory that has one.
    #[test]
    fn the_hint_that_points_at_a_box_s_log_is_a_command_that_parses() {
        // A project path with no shell metacharacter in it, so splitting on
        // whitespace is the whole of the lexing this needs; that a path
        // carrying one comes back out of a real shell whole is
        // `render::tests::a_word_of_a_printed_command_survives_the_shell_it_is_pasted_into`.
        let bx = crate::state::BoxRef::from_state_dir(PathBuf::from("/p/dev"), Path::new("/p"));
        let hint = bx.build_logs_command();
        let argv: Vec<&str> = hint.split_whitespace().collect();

        let cli = Cli::try_parse_from(&argv)
            .unwrap_or_else(|e| panic!("`{hint}` is not a command terra takes: {e}"));
        assert_eq!(cli.name.as_deref(), Some("dev"), "{hint}");
        assert_matches!(cli.cmd, Some(Cmd::Logs(_)), "{hint}");
        assert_eq!(cli.project.as_deref(), Some(Path::new("/p")), "{hint}");
        assert!(cli.validate().is_ok(), "{hint}");
    }

    /// Error-message verbs match clap in both directions: every spelling parses,
    /// and every clap subcommand has a spelling test.
    #[test]
    fn every_verb_is_worded_the_way_clap_spells_it() {
        // One parse per verb, typed as clap spells it - so argv's first word is
        // both what was typed and what `word` has to answer.
        let typed: &[&[&str]] = &[
            &["setup"],
            &["exec", "--", "ls"],
            &["sync", "./a", ":/b"],
            &["stop"],
            &["storage", "show"],
            &["rm"],
            &["show"],
            &["ls"],
            &["prune"],
            &["logs"],
            &["sessions"],
            &["detach", "--all"],
            &["completions", "bash"],
        ];
        let mut worded: Vec<&str> = Vec::new();
        for argv in typed {
            let full: Vec<&str> = std::iter::once("terra")
                .chain(argv.iter().copied())
                .collect();
            let parsed = Cli::try_parse_from(&full)
                .unwrap_or_else(|e| panic!("`terra {}` no longer parses: {e}", argv.join(" ")));
            let Some(cmd) = parsed.cmd else {
                panic!("`terra {}` parses to no verb", argv.join(" "))
            };
            let word = cmd.verb();
            assert_eq!(word, argv[0], "`{}` is worded as '{word}'", argv.join(" "));
            worded.push(argv[0]);
        }
        for sub in Cli::command().get_subcommands() {
            assert!(
                worded.contains(&sub.get_name()),
                "'{}' is a terra verb that no case here words - a message built \
                 from its verb would go unchecked",
                sub.get_name()
            );
        }
    }

    #[test]
    fn boot_deadlines_in_help_and_developer_docs_match_runtime() {
        let seconds = terra_runtime::orchestration::GUEST_BOOT_TIMEOUT.as_secs();
        let command = Cli::command();
        for name in ["detach", "agent_timeout"] {
            let argument = command
                .get_arguments()
                .find(|arg| arg.get_id() == name)
                .unwrap();
            let help = argument
                .get_long_help()
                .or_else(|| argument.get_help())
                .unwrap()
                .to_string();
            assert!(
                help.contains(&format!("{seconds} seconds")),
                "{name}: {help}"
            );
        }
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains(&format!("{seconds} seconds")));
        assert!(
            include_str!("../../../README.dev.md")
                .contains(&format!("boot deadline is {seconds} seconds"))
        );
    }

    /// The one exit code a script has to know about the bare form: a box that
    /// is already up, with no terminal to attach from and no `-d`, neither
    /// starts nor attaches. It was documented in the README only, which is not
    /// where somebody reading a CI failure looks.
    #[test]
    fn the_help_names_the_exit_code_for_a_box_that_is_already_running() {
        let help = Cli::command().render_long_help().to_string();
        assert!(
            help.contains(&crate::cmd::start::EXIT_VM_ALREADY_RUNNING.to_string()),
            "the bare form's exit code is not in `terra --help`:\n{help}"
        );
    }

    /// `--rebuild` rebuilds the filesystem; `--trust-recipe` accepts a recipe a
    /// guest could have written. One flag must never mean both.
    #[test]
    fn rebuilding_and_trusting_are_separate_flags() {
        let Some(Cmd::Setup(args)) =
            Cli::parse_from(["terra", "dev", "setup", "--trust-recipe"]).cmd
        else {
            panic!("expected setup")
        };
        assert!(args.trust_recipe && !args.rebuild);

        let Some(Cmd::Setup(args)) = Cli::parse_from(["terra", "dev", "setup", "--rebuild"]).cmd
        else {
            panic!("expected setup")
        };
        assert!(args.rebuild && !args.trust_recipe);
    }

    /// A detach is one client or every client - a bare `terra detach` with
    /// neither is a typo, and an id written with `--all` would be a cleanup
    /// nobody could predict.
    #[test]
    fn detach_takes_one_id_or_all() {
        assert!(Cli::try_parse_from(["terra", "dev", "detach", "3"]).is_ok());
        assert!(Cli::try_parse_from(["terra", "dev", "detach", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["terra", "dev", "detach"]).is_err());
        assert!(Cli::try_parse_from(["terra", "dev", "detach", "3", "--all"]).is_err());
        let Some(Cmd::Detach(args)) = Cli::parse_from(["terra", "dev", "detach", "3"]).cmd else {
            panic!("expected detach")
        };
        assert_eq!(args.id, Some(3));
        assert!(!args.all);
    }

    /// The timeout a stop uses is one number per role: the guest escalates to
    /// SIGKILL after [`DEFAULT_STOP_GRACE_SECS`], and the host
    /// waits that plus a teardown budget before killing the VM - taken from
    /// the flag whether or not the flag was given.
    #[test]
    fn the_stop_grace_has_one_default() {
        let Some(Cmd::Stop(stop_args)) = Cli::parse_from(["terra", "stop"]).cmd else {
            panic!("expected stop")
        };
        assert_eq!(
            stop_args.timeout,
            DEFAULT_STOP_GRACE_SECS + STOP_TEARDOWN_ALLOWANCE_SECS
        );
        let Some(Cmd::Stop(stop_args)) = Cli::parse_from(["terra", "stop", "-t", "5"]).cmd else {
            panic!("expected stop")
        };
        assert_eq!(stop_args.timeout, 5);
        let Some(Cmd::Stop(stop_args)) = Cli::parse_from(["terra", "stop", "--timeout", "5"]).cmd
        else {
            panic!("expected stop")
        };
        assert_eq!(stop_args.timeout, 5);
        assert!(Cli::try_parse_from(["terra", "stop", "-t"]).is_err());
        assert!(Cli::try_parse_from(["terra", "stop", "--timeout"]).is_err());
        assert!(Cli::try_parse_from(["terra", "stop", "--wait", "5"]).is_err());
        // Nothing times out for a stop `rm` never asked for.
        assert!(Cli::try_parse_from(["terra", "rm", "-t", "5"]).is_err());
        assert!(Cli::try_parse_from(["terra", "rm", "--timeout", "5"]).is_err());
        assert!(Cli::try_parse_from(["terra", "rm", "--force", "-t", "5"]).is_ok());
        assert!(Cli::try_parse_from(["terra", "rm", "--force", "--timeout", "5"]).is_ok());
        assert!(Cli::try_parse_from(["terra", "rm", "--force", "--wait", "5"]).is_err());
    }

    /// `terra setup` sets up; booting is `terra <box>`'s job. The boot flags
    /// used to ride on setup too, and which of the two commands you typed
    /// silently decided which sandbox setup ran in.
    #[test]
    fn setup_takes_no_boot_flags() {
        for flag in ["-d", "--foreground", "--root"] {
            assert!(
                Cli::try_parse_from(["terra", "dev", "setup", flag]).is_err(),
                "`terra dev setup {flag}` should be refused"
            );
        }
    }

    /// `show` redacts `env:` values by default, so printing them is a thing you
    /// ask for by name rather than a thing you can get by mistake - its output
    /// is made to be redirected into a file or pasted into a bug report.
    #[test]
    fn showing_env_values_is_asked_for_and_not_the_default() {
        let show = |flags: &[&str]| -> ShowArgs {
            let typed: Vec<&str> = ["terra", "dev", "show"]
                .iter()
                .chain(flags)
                .copied()
                .collect();
            let Some(Cmd::Show(parsed)) = Cli::parse_from(typed).cmd else {
                panic!("expected show")
            };
            parsed
        };
        assert!(!show(&[]).with_env_values);
        assert!(show(&["--with-env-values"]).with_env_values);
        assert!(!show(&[]).json);
        assert!(show(&["--json"]).json);
    }

    #[test]
    fn ls_json_and_tsv_conflict() {
        assert!(Cli::try_parse_from(["terra", "ls", "--json", "--tsv"]).is_err());
        let Some(Cmd::Ls(args)) = Cli::parse_from(["terra", "ls", "--json"]).cmd else {
            panic!("expected ls");
        };
        assert!(args.json);
        assert!(!args.tsv);
    }

    #[test]
    fn ls_filters_use_the_displayed_and_serialized_states() {
        use crate::state::BoxState;
        use clap::ValueEnum as _;

        for &box_state in BoxState::value_variants() {
            let value = box_state.to_possible_value().unwrap();
            assert_eq!(value.get_name(), box_state.to_string());
            assert_eq!(serde_json::to_value(box_state).unwrap(), value.get_name());
            let Some(Cmd::Ls(args)) =
                Cli::parse_from(["terra", "ls", "--state", value.get_name()]).cmd
            else {
                panic!("expected ls");
            };
            assert_eq!(args.states, [box_state]);
        }
        let Some(Cmd::Ls(args)) = Cli::parse_from([
            "terra",
            "ps",
            "--state",
            "stopped,not_created",
            "--state",
            "running",
            "-q",
        ])
        .cmd
        else {
            panic!("expected ls");
        };
        assert_eq!(
            args.states,
            [BoxState::Stopped, BoxState::NotCreated, BoxState::Running]
        );
        assert!(args.quiet);
        for state in ["", "unknown", "running,", "setting-up"] {
            assert!(Cli::try_parse_from(["terra", "ls", "--state", state]).is_err());
        }
        for format in ["--json", "--tsv"] {
            assert!(Cli::try_parse_from(["terra", "ls", "--quiet", format]).is_err());
        }
    }

    /// Whether an exec'd command gets a PTY was read off terra's own stdin and
    /// nothing else, so neither side could be asked for: a script driving
    /// something that only works on a terminal had no way to say so, and one
    /// capturing output could not ask for the bytes a redirect would get.
    #[test]
    fn an_exec_takes_a_terminal_from_the_flags_before_its_own_stdin() {
        let exec = |flags: &[&str]| -> ExecArgs {
            let typed: Vec<&str> = ["terra", "dev", "exec"]
                .iter()
                .chain(flags)
                .chain(["--", "true"].iter())
                .copied()
                .collect();
            let Some(Cmd::Exec(parsed)) = Cli::parse_from(typed).cmd else {
                panic!("expected exec")
            };
            parsed
        };

        // Unasked, it is still whatever terra itself was started at.
        for is_at_a_terminal in [false, true] {
            assert_eq!(
                exec(&[]).wants_a_terminal(is_at_a_terminal),
                is_at_a_terminal
            );
        }
        // …and each flag wins over that, from either side.
        for asked in [&["--tty"][..], &["-t"]] {
            assert!(exec(asked).wants_a_terminal(false), "{asked:?}");
            assert!(exec(asked).wants_a_terminal(true), "{asked:?}");
        }
        for refused in [&["--no-tty"][..], &["-T"]] {
            assert!(!exec(refused).wants_a_terminal(true), "{refused:?}");
            assert!(!exec(refused).wants_a_terminal(false), "{refused:?}");
        }
        // Asking for both is refused rather than one of them quietly winning.
        assert!(Cli::try_parse_from(["terra", "dev", "exec", "-t", "-T", "--", "true"]).is_err());
    }

    /// The two commands that talk to the agent wait for it by default - both
    /// are used interactively, and a bound that cannot be turned off would cut
    /// off a shell somebody is typing into. `--agent-timeout` is how a script
    /// asks for one; the name says what it bounds, because a bare `--timeout`
    /// read as a bound on the command itself.
    #[test]
    fn waiting_for_the_agent_is_unbounded_until_a_timeout_is_asked_for() {
        let Some(Cmd::Exec(args)) = Cli::parse_from(["terra", "exec", "--", "true"]).cmd else {
            panic!("expected exec")
        };
        assert_eq!(args.agent.agent_timeout, None);
        let Some(Cmd::Sync(args)) = Cli::parse_from(["terra", "sync", "./a", ":/b"]).cmd else {
            panic!("expected sync")
        };
        assert_eq!(args.agent.agent_timeout, None);

        let Some(Cmd::Exec(args)) =
            Cli::parse_from(["terra", "exec", "--agent-timeout", "5", "--", "true"]).cmd
        else {
            panic!("expected exec")
        };
        assert_eq!(args.agent.agent_timeout, Some(5));
        assert_eq!(
            Cli::parse_from(["terra", "--agent-timeout", "5"])
                .boot
                .agent
                .agent_timeout,
            Some(5)
        );
        let Some(Cmd::Sync(args)) =
            Cli::parse_from(["terra", "sync", "--agent-timeout", "5", ":/b", "./a"]).cmd
        else {
            panic!("expected sync")
        };
        assert_eq!(args.agent.agent_timeout, Some(5));
    }

    #[test]
    fn logs_can_select_guest_diagnostics() {
        let Some(Cmd::Logs(args)) = Cli::parse_from(["terra", "logs", "--diagnostics"]).cmd else {
            panic!("expected logs")
        };
        assert!(args.diagnostics);
    }

    #[test]
    fn logs_tail_flag_is_parsed() {
        let Some(Cmd::Logs(args)) = Cli::parse_from(["terra", "logs", "-n", "42"]).cmd else {
            panic!("expected logs")
        };
        assert_eq!(args.tail, Some(42));

        let Some(Cmd::Logs(args)) = Cli::parse_from(["terra", "logs", "--tail", "100"]).cmd else {
            panic!("expected logs")
        };
        assert_eq!(args.tail, Some(100));
    }

    /// Sync takes source, destination, optional flags, and the box is the ordinary one before the verb.
    #[test]
    fn sync_takes_two_paths_and_the_box_before_them() {
        let cli = Cli::parse_from(["terra", "dev", "sync", "./a.txt", "box:/tmp/a"]);
        assert_eq!(cli.name.as_deref(), Some("dev"));
        let Some(Cmd::Sync(args)) = cli.cmd else {
            panic!("expected sync")
        };
        assert_eq!(
            (args.src.as_str(), args.dst.as_str()),
            ("./a.txt", "box:/tmp/a")
        );
        assert!(!args.delete);
        assert!(!args.checksum);
        assert!(!args.dry_run);

        let Some(Cmd::Sync(args)) = Cli::parse_from([
            "terra",
            "sync",
            "--delete",
            "--checksum",
            "--dry-run",
            ":/etc/x",
            ".",
        ])
        .cmd
        else {
            panic!("expected sync")
        };
        assert_eq!((args.src.as_str(), args.dst.as_str()), (":/etc/x", "."));
        assert!(args.delete);
        assert!(args.checksum);
        assert!(args.dry_run);

        // Two paths exactly - a box smuggled in as a third is an error.
        assert!(Cli::try_parse_from(["terra", "sync", "dev", "a", "/b"]).is_err());
        assert!(Cli::try_parse_from(["terra", "sync", "a"]).is_err());
        // ...and removed verbs are gone
        assert!(Cli::try_parse_from(["terra", "put", "a", "/b"]).is_err());
        assert!(Cli::try_parse_from(["terra", "get", "/b", "a"]).is_err());
        assert!(Cli::try_parse_from(["terra", "cp", "a", "/b"]).is_err());
    }

    /// One boot runs one way: `-d` and `--foreground` name two of them, so the
    /// pair is refused rather than one silently winning.
    #[test]
    fn detach_and_foreground_are_mutually_exclusive() {
        let fg = Cli::parse_from(["terra", "dev", "--foreground"]);
        assert!(fg.boot.foreground && !fg.boot.detach);
        assert!(Cli::try_parse_from(["terra", "dev", "-d", "--foreground"]).is_err());
    }

    #[test]
    fn exec_requires_a_command_after_the_separator() {
        let cli = Cli::parse_from([
            "terra", "dev", "exec", "--root", "--", "apk", "add", "strace",
        ]);
        assert_eq!(cli.name.as_deref(), Some("dev"));
        let Some(Cmd::Exec(args)) = cli.cmd else {
            panic!("expected exec")
        };
        assert!(args.root);
        assert_eq!(args.command, ["apk", "add", "strace"]);

        assert!(Cli::try_parse_from(["terra", "dev", "exec"]).is_err());
        assert!(Cli::try_parse_from(["terra", "exec"]).is_err());
    }

    #[test]
    fn exec_accepts_workdir_and_env_flags() {
        let cli = Cli::parse_from([
            "terra", "dev", "exec", "-w", "/custom", "-e", "FOO=BAR", "--env", "BAZ=QUX", "-e",
            "BARE", "--", "pwd",
        ]);
        assert_eq!(cli.name.as_deref(), Some("dev"));
        let Some(Cmd::Exec(args)) = cli.cmd else {
            panic!("expected exec")
        };
        assert_eq!(args.workdir.as_deref(), Some("/custom"));
        assert_eq!(args.env, ["FOO=BAR", "BAZ=QUX", "BARE"]);
        assert_eq!(args.command, ["pwd"]);
    }

    /// The version string names the commit this build was made from; outside an
    /// exact release tag it reads `dev+<hash>` instead of the release version.
    #[test]
    fn version_names_the_built_commit() {
        let git = |args: &[&str]| -> Option<String> {
            let output = std::process::Command::new("git").args(args).output().ok()?;
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (output.status.success() && !stdout.is_empty()).then_some(stdout)
        };
        let Some(hash) = git(&["rev-parse", "--short", "HEAD"]) else {
            return;
        };
        let base = git(&["describe", "--tags", "--exact-match"]).map_or_else(
            || "dev".to_owned(),
            |tag| tag.strip_prefix('v').unwrap_or(&tag).to_owned(),
        );
        let expected = format!("{base}+{hash}");
        assert_eq!(Cli::command().get_version(), Some(expected.as_str()));
    }
}
