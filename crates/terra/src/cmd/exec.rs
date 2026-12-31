//! `terra <box> exec` - run one command in a running box, on a terminal of its
//! own. The pumping machinery it shares with sessions is [`crate::session`]'s.

use crate::recipe::resolve;
use crate::session::{self, pump_exec};
use anyhow::{Context, Result, anyhow, ensure};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use terra_protocol::{AgentService, ExecRequest, write_frame_async};

pub async fn run(
    args: &crate::cli::ExecArgs,
    name: Option<&str>,
    project_dir: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let env = resolve_exec_env(&args.env)?;
    let bx = &resolve::resolve_box(name, project_dir, resolve::Existence::MustExist)?;
    let mut stream = session::connect_to_running_agent(
        bx,
        "exec",
        AgentService::Exec,
        "exec service",
        args.agent.agent_timeout,
    )
    .await?;

    let tty = args.wants_a_terminal(is_at_a_terminal);
    let req = ExecRequest {
        argv: args.command.clone(),
        as_root: args.root,
        tty: tty.then(|| session::read_terminal_size().unwrap_or(session::DEFAULT_TERMINAL_SIZE)),
        workdir: args.workdir.clone(),
        env,
    };
    write_frame_async(&mut stream, &req)
        .await
        .context("sending the exec request")?;
    Ok(ExitCode::from(crate::exit_status_byte(
        pump_exec(stream, tty).await?,
    )))
}

fn resolve_exec_env(entries: &[String]) -> Result<BTreeMap<String, String>> {
    entries
        .iter()
        .map(|entry| {
            ensure!(
                !entry.is_empty() && !entry.starts_with('='),
                "invalid env `{entry}`: empty variable name"
            );
            if let Some((name, value)) = entry.split_once('=') {
                return Ok((name.to_owned(), value.to_owned()));
            }
            let value = std::env::var(entry)
                .map_err(|_| anyhow!("environment variable `{entry}` is not set on the host"))?;
            Ok((entry.clone(), value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(entry: &str) -> Result<BTreeMap<String, String>> {
        resolve_exec_env(&[entry.to_owned()])
    }

    #[test]
    fn env_entries_set_a_value_or_pass_the_host_one() {
        for (entry, name, value) in [
            ("FOO=BAR", "FOO", "BAR"),
            ("FOO=BAR=BAZ", "FOO", "BAR=BAZ"),
            ("FOO=", "FOO", ""),
            ("CARGO_PKG_NAME", "CARGO_PKG_NAME", env!("CARGO_PKG_NAME")),
        ] {
            assert_eq!(
                resolve(entry).unwrap(),
                BTreeMap::from([(name.to_owned(), value.to_owned())])
            );
        }
    }

    #[test]
    fn invalid_env_entries_are_refused() {
        for (entry, reason) in [
            ("", "empty variable name"),
            ("=BAR", "empty variable name"),
            ("TERRA_TEST_UNSET", "is not set on the host"),
        ] {
            let error = resolve(entry).unwrap_err().to_string();
            assert!(error.contains(reason), "{entry}: {error}");
        }
    }
}
