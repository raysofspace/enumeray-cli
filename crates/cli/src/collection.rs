use crate::data_tree::{self, Entry, Fingerprint, directory_at, split};
use crate::local::{self, Dir, canonical, required_number};
use crate::net::Session;
use crate::submission::copy_hashed;
use crate::transfer::{self, Blob};
use crate::{Error, Result};
use rustix::fs::Mode;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;

fn blob<'a>(file: &Fingerprint<'a>) -> Blob<'a> {
    Blob {
        id: file.blob.expect("validated blob ID"),
        size: file.size,
        digest: file.digest,
    }
}

fn conflict() -> Error {
    Error::new(
        1,
        "file_conflict",
        "An existing output conflicts with the finalized inventory",
    )
}

pub fn install(
    session: &Session,
    run: &Dir,
    result: &Value,
    selected: Option<&str>,
    deadline: Option<Instant>,
) -> Result<bool> {
    if !result["complete"].is_boolean() {
        return Err(Error::invalid("Invalid result completeness flag"));
    }
    let manifest = data_tree::inventory(&result["entries"], true)?;
    if let Some(path) = selected {
        local::portable(path)?;
        if !manifest
            .iter()
            .any(|entry| entry.path == path && entry.file.is_some())
        {
            return Err(Error::invalid(
                "The selected path is not a regular file in this result",
            ));
        }
    }
    let entries: Vec<_> = manifest
        .iter()
        .filter(|entry| {
            selected.is_none_or(|path| {
                entry.path == path
                    || path
                        .strip_prefix(entry.path)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .collect();
    let existing = open_outputs(run)?;
    let present = preflight(existing.as_ref(), &entries, deadline)?;
    let outputs = run.ensure("outputs")?;
    bound(run, &outputs, "", &outputs)?;
    let scratch = run.ensure(".download")?;
    for entry in &entries {
        let (parent, name) = split(entry.path);
        let folder = directory_at(&outputs, parent)?;
        if let Some(file) = &entry.file {
            transfer::download(
                |method, path| Ok(session.request(method, path)),
                &scratch,
                blob(file),
                &folder,
                name,
                deadline,
                || bound(run, &outputs, parent, &folder),
            )?;
        } else {
            bound(run, &outputs, parent, &folder)?;
            folder.ensure(name)?;
        }
    }
    verify_tree(run, &outputs, &entries, deadline)?;
    Ok(selected.is_some_and(|path| present.contains(path)))
}

fn open_outputs(root: &Dir) -> Result<Option<Dir>> {
    let names = root.names()?;
    if names
        .iter()
        .any(|name| name != "outputs" && local::folded(name) == "outputs")
    {
        return Err(conflict());
    }
    if root.stat("outputs")?.is_none() {
        return Ok(None);
    }
    let outputs = root.child("outputs").map_err(|_| conflict())?;
    bound(root, &outputs, "", &outputs)?;
    Ok(Some(outputs))
}

fn preflight<'a>(
    outputs: Option<&Dir>,
    entries: &[&Entry<'a>],
    deadline: Option<Instant>,
) -> Result<BTreeSet<&'a str>> {
    let mut present = BTreeSet::new();
    if let Some(outputs) = outputs {
        let mut existing = BTreeMap::new();
        for entry in entries {
            let (parent, name) = split(entry.path);
            if !parent.is_empty() && !present.contains(parent) {
                continue;
            }
            let folder = directory_at(outputs, parent).map_err(|_| conflict())?;
            if !existing.contains_key(parent) {
                let mut names = BTreeMap::new();
                for name in folder.names()? {
                    if names.insert(local::folded(&name), name).is_some() {
                        return Err(conflict());
                    }
                }
                existing.insert(parent, names);
            }
            if existing[parent]
                .get(&local::folded(name))
                .is_some_and(|local| local != name)
            {
                return Err(conflict());
            }
            if folder.stat(name)?.is_none() {
                continue;
            }
            if let Some(file) = &entry.file {
                let matches = transfer::check_local_until(&folder, name, &blob(file), deadline)
                    .map_err(|error| {
                        if transfer::deadline_reached(&error) {
                            error
                        } else {
                            conflict()
                        }
                    })?;
                if !matches {
                    return Err(conflict());
                }
            } else {
                directory_at(outputs, entry.path).map_err(|_| conflict())?;
            }
            present.insert(entry.path);
        }
    }
    Ok(present)
}

fn verify_tree(
    root: &Dir,
    outputs: &Dir,
    entries: &[&Entry<'_>],
    deadline: Option<Instant>,
) -> Result<()> {
    bound(root, outputs, "", outputs)?;
    if preflight(Some(outputs), entries, deadline)?.len() != entries.len() {
        return Err(conflict());
    }
    bound(root, outputs, "", outputs)
}

fn bound(root: &Dir, outputs: &Dir, parent: &str, folder: &Dir) -> Result<()> {
    let before = root.identity()?;
    let current = Dir::open(&root.path, false)?.identity()?;
    if (before.st_dev, before.st_ino) != (current.st_dev, current.st_ino)
        || !outputs.is_bound_to(root, "outputs")?
        || !root.same_mount_as(outputs)?
    {
        return Err(conflict());
    }
    let actual = directory_at(outputs, parent)?.identity()?;
    let opened = folder.identity()?;
    if (actual.st_dev, actual.st_ino) != (opened.st_dev, opened.st_ino) {
        return Err(conflict());
    }
    Ok(())
}

pub fn export(
    session: &Session,
    workspace: &Dir,
    run: &Dir,
    record: &Value,
    path: &Path,
) -> Result<()> {
    for private in [
        workspace.path.join("runs"),
        workspace.path.join("inputs"),
        workspace.path.join(".enumeray"),
        session.state_dir.clone(),
    ] {
        if private.starts_with(path) || path.starts_with(private) {
            return Err(Error::invalid(
                "The export destination overlaps a data or control directory",
            ));
        }
    }
    let state = Dir::open(&session.state_dir, false)?.ensure("export-locks")?;
    let _lock = state.lock(&local::hash(path.as_os_str().as_bytes()))?;
    let entries = data_tree::inventory(&record["observation"]["result"]["entries"], true)?;
    let entries: Vec<_> = entries.iter().collect();
    let source = run.child("outputs")?;
    verify_tree(run, &source, &entries, None)?;
    let destination = Dir::open(path, true)?;
    let record_exists = existing_record(&destination, record)?;
    let existing = open_outputs(&destination)?;
    preflight(existing.as_ref(), &entries, None)?;
    let outputs = destination.ensure("outputs")?;
    bound(&destination, &outputs, "", &outputs)?;
    let temporary = format!(".export-{}", local::unique());
    let scratch = destination.mkdir(&temporary)?;
    let copied = (|| {
        for entry in &entries {
            let (parent, name) = split(entry.path);
            let folder = directory_at(&outputs, parent)?;
            bound(&destination, &outputs, parent, &folder)?;
            let Some(file) = &entry.file else {
                folder.ensure(name)?;
                continue;
            };
            if folder.stat(name)?.is_some() {
                if !transfer::check_local(&folder, name, &blob(file)).map_err(|_| conflict())? {
                    return Err(conflict());
                }
                continue;
            }
            let original = directory_at(&source, parent)?.data_file(name)?;
            let staging = local::unique();
            let mut pending = scratch.create_file(&staging, Mode::RUSR | Mode::WUSR)?;
            let read = std::io::Read::take(original, file.size + 1);
            let (size, digest) = copy_hashed(read, &mut pending)?;
            if size != file.size || digest != file.digest {
                return Err(Error::corruption());
            }
            pending.sync_all()?;
            bound(&destination, &outputs, parent, &folder)?;
            if let Err(error) = scratch.install_file(&staging, &folder, name) {
                if folder.stat(name)?.is_none() {
                    return Err(error);
                }
                if !transfer::check_local(&folder, name, &blob(file)).map_err(|_| conflict())? {
                    return Err(conflict());
                }
            }
        }
        verify_tree(&destination, &outputs, &entries, None)?;
        if record_exists {
            if !existing_record(&destination, record)? {
                return Err(conflict());
            }
        } else if let Err(error) = destination.write_private_file("run.json", &canonical(record)?)
            && !existing_record(&destination, record)?
        {
            return Err(error);
        }
        Ok(())
    })();
    let cleanup = std::fs::remove_dir_all(&scratch.path).map_err(Error::from);
    copied.and(cleanup)
}

fn existing_record(root: &Dir, record: &Value) -> Result<bool> {
    if root
        .names()?
        .iter()
        .any(|name| name != "run.json" && local::folded(name) == "run.json")
    {
        return Err(conflict());
    }
    if root.stat("run.json")?.is_none() {
        return Ok(false);
    }
    let existing = root
        .json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)
        .map_err(|_| conflict())?;
    let mut expected = record.clone();
    let mut saved = existing;
    let wanted = expected
        .as_object_mut()
        .and_then(|row| row.remove("observation"))
        .ok_or_else(conflict)?;
    let original = saved
        .as_object_mut()
        .and_then(|row| row.remove("observation"))
        .ok_or_else(conflict)?;
    if canonical(&expected)? != canonical(&saved)? || !compatible(&original, &wanted)? {
        return Err(conflict());
    }
    Ok(true)
}

fn compatible(left: &Value, right: &Value) -> Result<bool> {
    let lr = required_number(left, "observation_revision").map_err(|_| conflict())?;
    let rr = required_number(right, "observation_revision").map_err(|_| conflict())?;
    if lr == rr {
        return Ok(canonical(left)? == canonical(right)?);
    }
    let (older, newer) = if lr < rr {
        (left, right)
    } else {
        (right, left)
    };
    let fixed = [
        "run_id",
        "share",
        "version_id",
        "accepted_at",
        "publisher",
        "max_output_bytes",
        "description",
        "state",
        "result",
    ];
    let settled = ["started_at", "finished_at", "expires_at"];
    let same_fields = older
        .as_object()
        .zip(newer.as_object())
        .is_some_and(|(before, after)| before.keys().eq(after.keys()));
    let valid_changes = [older, newer].iter().all(|observation| {
        matches!(
            observation["cancellation"].as_str(),
            Some("none" | "requested" | "unsupported" | "confirmed" | "superseded")
        ) && observation["logs_closed"].is_boolean()
            && settled.iter().all(|key| {
                observation[*key].is_null()
                    || observation[*key].as_str().is_some_and(|value| {
                        value.ends_with('Z')
                            && time::OffsetDateTime::parse(
                                value,
                                &time::format_description::well_known::Rfc3339,
                            )
                            .is_ok()
                    })
            })
    });
    Ok(same_fields
        && valid_changes
        && !older["result"].is_null()
        && fixed.iter().all(|key| older[*key] == newer[*key])
        && settled
            .iter()
            .all(|key| older[*key].is_null() || older[*key] == newer[*key])
        && (older["logs_closed"] != true || newer["logs_closed"] == true)
        && ["execution_budget", "recovery"]
            .iter()
            .all(|key| older[*key] == newer[*key]))
}
