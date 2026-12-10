//! `terra ls` - list this directory's boxes, or every box on this machine.

use crate::recipe::resolve;
use crate::state::{BoxRef, BoxState};
use crate::{recipe, render, state};
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// `project_dir` limits the listing to that project's boxes; `None` covers the
/// whole machine.
pub fn run(args: &crate::cli::LsArgs, project_dir: Option<&Path>) -> Result<ExitCode> {
    let listed = match project_dir {
        Some(project_dir) => list_boxes_of_project(project_dir)?,
        None => list_boxes_on_this_machine()?,
    };
    let readable = read_box_states(listed);
    let exit_code = if readable.has_skipped_a_box {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    let selected_boxes: Vec<_> = readable
        .boxes
        .into_iter()
        .filter(|(_, box_state)| args.states.is_empty() || args.states.contains(box_state))
        .collect();
    if args.quiet {
        let mut out = std::io::stdout().lock();
        for (bx, _) in selected_boxes {
            render::finish_stdout_write(writeln!(
                out,
                "{}",
                render::escape_printable(bx.get_name())
            ))?;
        }
        return Ok(exit_code);
    }
    if args.tsv {
        let mut out = std::io::stdout().lock();
        for (bx, box_state) in selected_boxes {
            render::finish_stdout_write(writeln!(out, "{}", format_tsv_line(&bx, box_state)))?;
        }
        return Ok(exit_code);
    }
    if args.json {
        let entries: Vec<BoxEntry<'_>> = selected_boxes
            .iter()
            .map(|(bx, box_state)| {
                let (pid, process_identity) = if *box_state == BoxState::Running {
                    bx.read_vm_process()
                        .map_or((None, None), |vm| (Some(vm.pid), vm.process_identity))
                } else {
                    (None, None)
                };
                BoxEntry {
                    name: bx.get_name(),
                    state: *box_state,
                    project_dir: bx.get_project_dir(),
                    dir: bx.get_dir(),
                    pid,
                    process_identity,
                }
            })
            .collect();
        let json = serde_json::to_string_pretty(&entries).context("serializing boxes to json")?;
        let mut out = std::io::stdout().lock();
        render::finish_stdout_write(writeln!(out, "{json}"))?;
        return Ok(exit_code);
    }

    if selected_boxes.is_empty() {
        if !args.states.is_empty() {
            eprintln!("terra: no boxes match the requested states");
        } else if let Some(project_dir) = project_dir {
            eprintln!(
                "terra: no boxes in {} - `terra <box> setup` makes one",
                render::escape_printable_path(project_dir)
            );
        } else {
            eprintln!("terra: no boxes on this machine");
        }
        return Ok(exit_code);
    }
    let mut out = std::io::stdout().lock();
    for (bx, box_state) in selected_boxes {
        let entry = if project_dir.is_some() {
            format_entry(&bx, box_state, &render::escape_printable(bx.get_name()))
        } else {
            format_machine_wide_entry(&bx, box_state)
        };
        render::finish_stdout_write(writeln!(out, "{entry}"))?;
    }
    Ok(exit_code)
}

/// The listed boxes whose state could be read.
pub(crate) struct ReadableBoxes {
    pub(crate) boxes: Vec<(BoxRef, BoxState)>,
    /// Whether an unreadable box was reported on stderr and left out.
    pub(crate) has_skipped_a_box: bool,
}

pub(crate) fn read_box_states(listed: Vec<Result<BoxRef>>) -> ReadableBoxes {
    let mut readable = ReadableBoxes {
        boxes: Vec::new(),
        has_skipped_a_box: false,
    };
    for listed_box in listed {
        match listed_box.and_then(read_box_state) {
            Ok(entry) => readable.boxes.push(entry),
            Err(error) => {
                eprintln!(
                    "terra: skipping unreadable box state: {}",
                    render::render_error(&error)
                );
                readable.has_skipped_a_box = true;
            }
        }
    }
    readable
}

fn read_box_state(bx: BoxRef) -> Result<(BoxRef, BoxState)> {
    let box_state = bx.get_state().with_context(|| bx.to_string())?;
    Ok((bx, box_state))
}

/// The machine-wide listing entry for one box.
pub(crate) fn format_machine_wide_entry(bx: &BoxRef, box_state: BoxState) -> String {
    let label = format!(
        "{} ({})",
        render::escape_printable_path(bx.get_project_dir()),
        render::escape_printable(bx.get_name())
    );
    format_entry(bx, box_state, &label)
}

fn format_entry(bx: &BoxRef, box_state: BoxState, label: &str) -> String {
    if box_state == BoxState::NotCreated {
        format!("{box_state:<12} {label}")
    } else {
        format!(
            "{box_state:<12} {label}\n  files: {}",
            render::escape_printable_path(bx.get_dir())
        )
    }
}

fn format_tsv_line(bx: &BoxRef, box_state: BoxState) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        box_state,
        render::escape_printable(bx.get_name()),
        render::escape_printable_path(bx.get_project_dir()),
        render::escape_printable_path(bx.get_dir())
    )
}

#[derive(serde::Serialize)]
struct BoxEntry<'a> {
    name: &'a str,
    state: BoxState,
    project_dir: &'a Path,
    dir: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    /// Opaque platform-specific process start identity token (Linux ticks
    /// since boot, macOS epoch microseconds, Windows FILETIME) used to
    /// distinguish the running VM from a recycled PID.
    #[serde(skip_serializing_if = "Option::is_none")]
    process_identity: Option<u64>,
}

pub(crate) fn list_boxes_of_project(project_dir: &Path) -> Result<Vec<Result<BoxRef>>> {
    // Listing is what you reach for to find out what is wrong, so a broken
    // manifest must not be the thing that stops it.
    Ok(resolve::list_known_names(
        project_dir,
        recipe::load_manifest_or_warn(project_dir).as_ref(),
    )?
    .iter()
    .map(|n| BoxRef::resolve(project_dir, n))
    .collect())
}

/// Every box under [`state::get_box_home_path`], sorted by the directory it belongs
/// to, then an error for each project whose box state cannot be read. A slug
/// that never recorded an origin label is not ours to list.
pub(crate) fn list_boxes_on_this_machine() -> Result<Vec<Result<BoxRef>>> {
    let home = state::get_box_home_path()?;
    let mut boxes: Vec<(PathBuf, String, PathBuf)> = Vec::new();
    let mut unreadable_projects = Vec::new();
    let projects = match std::fs::read_dir(&home) {
        Ok(projects) => projects,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", home.display())),
    }
    .collect::<std::io::Result<Vec<_>>>()?;
    for project in projects
        .into_iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
    {
        let project = project.path();
        let origin = match state::read_origin(&project) {
            Ok(Some(origin)) => origin,
            Ok(None) => continue,
            Err(error) => {
                let label = project.join(state::ORIGIN_FILE);
                unreadable_projects.push(
                    anyhow::Error::new(error).context(format!("reading {}", label.display())),
                );
                continue;
            }
        };
        let project_boxes = match state::list_boxes_in(&project) {
            Ok(boxes) => boxes,
            Err(error) => {
                unreadable_projects
                    .push(error.context(format!("every box of {}", origin.display())));
                continue;
            }
        };
        for (name, dir) in project_boxes {
            boxes.push((origin.clone(), name, dir));
        }
    }
    boxes.sort();
    Ok(boxes
        .into_iter()
        .map(|(origin, _, dir)| Ok(BoxRef::from_state_dir(dir, &origin)))
        .chain(unreadable_projects.into_iter().map(Err))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn unreadable_project_state_does_not_hide_other_boxes() {
        use std::os::unix::fs::PermissionsExt;

        if crate::sys::is_host_root() {
            return;
        }
        let _home = crate::sys::TestHome::new();
        let projects = tempfile::tempdir().unwrap();
        let visible = BoxRef::resolve(&projects.path().join("visible"), "dev").unwrap();
        let unreadable = BoxRef::resolve(&projects.path().join("unreadable"), "dev").unwrap();
        for bx in [&visible, &unreadable] {
            std::fs::create_dir_all(bx.get_dir()).unwrap();
            bx.write_origin().unwrap();
        }
        let unreadable_project = unreadable.get_dir().parent().unwrap();
        std::fs::set_permissions(unreadable_project, std::fs::Permissions::from_mode(0o100))
            .unwrap();
        let listed = list_boxes_on_this_machine();
        std::fs::set_permissions(unreadable_project, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let readable = read_box_states(listed.unwrap());
        assert!(readable.has_skipped_a_box);
        assert_eq!(readable.boxes.len(), 1);
        assert_eq!(readable.boxes[0].0.get_dir(), visible.get_dir());
    }

    /// A project whose origin label cannot be read is reported, not taken for a slug that is not
    /// terra's, so `ls --all` and a bare `prune` say they could not see its boxes.
    #[test]
    fn an_unreadable_origin_label_is_reported() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(project.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let label = bx.get_dir().parent().unwrap().join(state::ORIGIN_FILE);
        std::fs::create_dir(&label).unwrap();
        let readable = read_box_states(list_boxes_on_this_machine().unwrap());
        assert!(readable.has_skipped_a_box);
        assert!(readable.boxes.is_empty());
    }

    /// `--tsv` is the one format scripts may rely on, so the line itself is
    /// the contract: four tab-separated fields - state, name, directory,
    /// files - in that order. The human listing is prose and free to change;
    /// this one is not.
    #[test]
    fn a_tsv_line_is_four_fields_in_the_promised_order() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(crate::state::ROOTFS_FILE), b"image").unwrap();
        std::fs::write(bx.get_dir().join(crate::state::RECIPE_FILE), "{}").unwrap();
        bx.write_setup_stamp().unwrap();

        let line = format_tsv_line(&bx, bx.get_state().unwrap());
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            fields,
            [
                "stopped".to_string(),
                "dev".to_string(),
                dir.path().display().to_string(),
                bx.get_dir().display().to_string(),
            ],
            "{line}"
        );
    }

    #[test]
    fn a_json_listing_is_an_array_with_promised_fields() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(crate::state::ROOTFS_FILE), b"image").unwrap();
        std::fs::write(bx.get_dir().join(crate::state::RECIPE_FILE), "{}").unwrap();
        bx.write_setup_stamp().unwrap();

        let entries = vec![
            BoxEntry {
                name: bx.get_name(),
                state: bx.get_state().unwrap(),
                project_dir: bx.get_project_dir(),
                dir: bx.get_dir(),
                pid: None,
                process_identity: None,
            },
            BoxEntry {
                name: bx.get_name(),
                state: state::BoxState::Running,
                project_dir: bx.get_project_dir(),
                dir: bx.get_dir(),
                pid: Some(1234),
                process_identity: Some(5678),
            },
        ];
        let json = serde_json::to_string(&entries).unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["name"], "dev");
        assert_eq!(parsed[0]["state"], "stopped");
        assert_eq!(parsed[0]["project_dir"], dir.path().to_str().unwrap());
        assert_eq!(parsed[0]["dir"], bx.get_dir().to_str().unwrap());
        assert!(parsed[0].get("pid").is_none());
        assert!(parsed[0].get("process_identity").is_none());
        assert_eq!(parsed[1]["pid"], 1234);
        assert_eq!(parsed[1]["process_identity"], 5678);
    }
}
