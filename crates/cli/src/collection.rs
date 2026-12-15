use crate::data_tree::{self, Entry, Fingerprint, directory_at, split};
use crate::local::{self, Dir, canonical, required_number};
use crate::net::{Session, check_collection_deadline};
use crate::submission::{copy_hashed, migrated_cancellation, observation_order};
use crate::transfer::{self, Blob, Retry};
use crate::{Error, Result};
use rustix::fs::{FileType, Mode};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn blob<'a>(file: &Fingerprint<'a>) -> Blob<'a> {
    Blob {
        id: file.blob.expect("validated blob ID"),
        size: file.size,
        digest: file.digest,
    }
}

pub(crate) fn conflict() -> Error {
    Error::new(
        1,
        "file_conflict",
        "An existing output conflicts with the finalized inventory",
    )
}

pub(crate) fn result_entries(result: &Value) -> Result<Vec<Entry<'_>>> {
    if !result.as_object().is_some_and(|fields| fields.len() == 2)
        || !result["complete"].is_boolean()
    {
        return Err(Error::invalid("Invalid finalized result"));
    }
    data_tree::inventory(&result["entries"], true)
}

pub(crate) fn validate_observation(run: &Value) -> Result<()> {
    let fields = [
        "run_id",
        "share",
        "version_id",
        "publisher",
        "description",
        "max_output_bytes",
        "observation_revision",
        "state",
        "cancellation",
        "accepted_at",
        "started_at",
        "finished_at",
        "execution_budget",
        "logs_closed",
        "result",
        "recovery",
        "expires_at",
    ];
    let publisher = &run["publisher"];
    let budget = &run["execution_budget"];
    if !has_fields(run, &fields)
        || !valid_run_metadata(run)
        || !has_fields(publisher, &["user_id", "email"])
        || !publisher["user_id"].as_str().is_some_and(local::uuid)
        || !publisher["email"].as_str().is_some_and(|email| {
            email.trim_matches([' ', '\t']) == email && crate::access::mailbox(email).is_ok()
        })
        || !run["description"]
            .as_str()
            .is_some_and(|text| text.chars().count() <= 4096)
        || !run["max_output_bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes <= data_tree::MAX_TOTAL)
        || !run["observation_revision"]
            .as_u64()
            .is_some_and(|revision| revision <= 9_007_199_254_740_991)
        || !matches!(
            run["cancellation"].as_str(),
            Some("none" | "requested" | "unsupported" | "confirmed" | "superseded")
        )
        || !["started_at", "finished_at"]
            .iter()
            .all(|field| nullable_timestamp(&run[*field]))
        || !run["logs_closed"].is_boolean()
        || (!budget.is_null()
            && !(has_fields(budget, &["seconds", "deadline", "requested_at"])
                && budget["seconds"]
                    .as_u64()
                    .is_some_and(|seconds| (1..=u64::from(u32::MAX)).contains(&seconds))
                && nullable_timestamp(&budget["deadline"])
                && nullable_timestamp(&budget["requested_at"])))
    {
        return Err(Error::local(
            "The run observation is incompatible with the protocol",
        ));
    }
    if !run["result"].is_null() {
        result_entries(&run["result"]).map_err(|_| {
            Error::new(
                1,
                "integrity_error",
                "The finalized result inventory is invalid",
            )
        })?;
    }
    Ok(())
}

pub(crate) fn validate_run_summary(run: &Value) -> Result<()> {
    let fields = [
        "run_id",
        "share",
        "share_name",
        "version_id",
        "accepted_at",
        "state",
        "result_ready",
        "recovery",
        "expires_at",
    ];
    if !has_fields(run, &fields)
        || !valid_run_metadata(run)
        || !run["share_name"]
            .as_str()
            .is_some_and(|name| crate::publication::label(name).is_ok())
        || !run["result_ready"].is_boolean()
    {
        return Err(Error::local(
            "The service returned invalid retained run metadata",
        ));
    }
    Ok(())
}

fn valid_run_metadata(run: &Value) -> bool {
    let recovery = &run["recovery"];
    ["run_id", "version_id"]
        .iter()
        .all(|field| run[*field].as_str().is_some_and(local::uuid))
        && run["share"].as_str().is_some_and(local::share_ref)
        && matches!(
            run["state"].as_str(),
            Some("queued" | "running" | "unknown" | "succeeded" | "failed" | "cancelled")
        )
        && valid_timestamp(&run["accepted_at"])
        && nullable_timestamp(&run["expires_at"])
        && (recovery.is_null()
            || (has_fields(recovery, &["reason", "deadline", "closed_at"])
                && matches!(
                    recovery["reason"].as_str(),
                    Some("worker_unavailable" | "execution_or_delivery")
                )
                && valid_timestamp(&recovery["deadline"])
                && nullable_timestamp(&recovery["closed_at"])))
}

fn has_fields(value: &Value, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
    })
}

pub fn install(
    session: &Session,
    run: &Dir,
    result: &Value,
    selected: Option<&str>,
    deadline: Option<Instant>,
    mut note_missing: impl FnMut(),
) -> Result<bool> {
    let manifest = result_entries(result)?;
    let entries = select_entries(&manifest, selected)?;
    let existing = open_outputs(run, deadline)?;
    let retry = Retry::collection(deadline);
    let present = preflight(existing.as_ref(), &entries, retry, &mut note_missing)?;
    let was_matching = selected.is_some_and(|path| present.contains(path));
    check_collection_deadline(deadline)?;
    let outputs = run.ensure("outputs")?;
    bound(run, &outputs, "", &outputs)?;
    check_collection_deadline(deadline)?;
    let scratch = run.ensure(".download")?;
    install_entries(
        run,
        &outputs,
        &entries,
        &present,
        retry,
        note_missing,
        |folder, parent, name, file| {
            transfer::download(
                |method, path| Ok(session.request(method, path)),
                &scratch,
                file,
                folder,
                name,
                retry,
                || bound(run, &outputs, parent, folder),
            )
        },
    )?;
    Ok(was_matching)
}

pub(crate) fn select_entries<'a, 'b>(
    manifest: &'a [Entry<'b>],
    selected: Option<&str>,
) -> Result<Vec<&'a Entry<'b>>> {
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
    Ok(manifest
        .iter()
        .filter(|entry| {
            selected.is_none_or(|path| {
                entry.path == path
                    || path
                        .strip_prefix(entry.path)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .collect())
}

pub(crate) fn install_entries(
    root: &Dir,
    outputs: &Dir,
    entries: &[&Entry<'_>],
    present: &BTreeSet<&str>,
    retry: Retry<'_>,
    mut note_missing: impl FnMut(),
    mut download: impl FnMut(&Dir, &str, &str, Blob<'_>) -> Result<()>,
) -> Result<()> {
    for entry in entries {
        retry.check()?;
        let (parent, name) = split(entry.path);
        let folder = directory_at(outputs, parent)?;
        if present.contains(entry.path) && folder.stat(name)?.is_none() {
            note_missing();
        }
        if let Some(file) = &entry.file {
            download(&folder, parent, name, blob(file))?;
        } else {
            bound(root, outputs, parent, &folder)?;
            retry.check()?;
            folder.ensure(name)?;
        }
    }
    verify_tree(root, outputs, entries, retry, note_missing)
}

pub(crate) fn open_outputs(root: &Dir, deadline: Option<Instant>) -> Result<Option<Dir>> {
    let names = root.names_checked(|| check_collection_deadline(deadline))?;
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

pub(crate) fn preflight<'a>(
    outputs: Option<&Dir>,
    entries: &[&Entry<'a>],
    retry: Retry<'_>,
    mut note_missing: impl FnMut(),
) -> Result<BTreeSet<&'a str>> {
    let mut present = BTreeSet::new();
    if let Some(outputs) = outputs {
        let mut existing = BTreeMap::new();
        for entry in entries {
            retry.check()?;
            let (parent, name) = split(entry.path);
            if !parent.is_empty() && !present.contains(parent) {
                continue;
            }
            let folder = directory_at(outputs, parent).map_err(|_| conflict())?;
            if !existing.contains_key(parent) {
                let mut names = BTreeMap::new();
                for name in folder.names_checked(|| retry.check().map(|_| ()))? {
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
                note_missing();
                continue;
            }
            if let Some(file) = &entry.file {
                let matches = transfer::matches_local(&folder, name, &blob(file), retry).map_err(
                    |error| {
                        if error.status == 130 || transfer::deadline_reached(&error) {
                            error
                        } else {
                            conflict()
                        }
                    },
                )?;
                if !matches {
                    return Err(conflict());
                }
            } else {
                directory_at(outputs, entry.path).map_err(|_| conflict())?;
            }
            present.insert(entry.path);
        }
    } else if !entries.is_empty() {
        note_missing();
    }
    Ok(present)
}

fn verify_tree(
    root: &Dir,
    outputs: &Dir,
    entries: &[&Entry<'_>],
    retry: Retry<'_>,
    note_missing: impl FnMut(),
) -> Result<()> {
    retry.check()?;
    bound(root, outputs, "", outputs)?;
    if preflight(Some(outputs), entries, retry, note_missing)?.len() != entries.len() {
        return Err(conflict());
    }
    retry.check()?;
    bound(root, outputs, "", outputs)
}

pub(crate) fn bound(root: &Dir, outputs: &Dir, parent: &str, folder: &Dir) -> Result<()> {
    if !root.same_directory(&Dir::open(&root.path, false)?)?
        || !outputs.is_bound_to(root, "outputs")?
        || !root.same_mount_as(outputs)?
    {
        return Err(conflict());
    }
    if !directory_at(outputs, parent)?.same_directory(folder)? {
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
    let entries = data_tree::inventory(&record["observation"]["result"]["entries"], true)?;
    let entries: Vec<_> = entries.iter().collect();
    let source = run.child("outputs")?;
    verify_tree(run, &source, &entries, Retry::default(), || {})?;
    let state = Dir::open(&session.state_dir, false)?;
    let destination = open_export(path, workspace, run, &state)?;
    let identity = destination.identity()?;
    let locks = state.ensure("export-locks")?;
    let lock = format!("{}-{}", identity.st_dev, identity.st_ino);
    let _lock = locks.lock(&lock)?;
    let record_exists = existing_record(&destination, record)?;
    let existing = open_outputs(&destination, None)?;
    preflight(existing.as_ref(), &entries, Retry::default(), || {})?;
    let outputs = destination.ensure("outputs")?;
    bound(&destination, &outputs, "", &outputs)?;
    with_export_scratch(&destination, &locks, &lock, |scratch| {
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
            if !scratch.install_exclusive(&staging, &folder, name)? {
                if !transfer::check_local(&folder, name, &blob(file)).map_err(|_| conflict())? {
                    return Err(conflict());
                }
                folder.sync()?;
            }
        }
        verify_tree(&destination, &outputs, &entries, Retry::default(), || {})?;
        if record_exists {
            if !existing_record(&destination, record)? {
                return Err(conflict());
            }
        } else {
            scratch.write_private_file("run.json", &canonical(record)?)?;
            bound(&destination, &outputs, "", &outputs)?;
            if !scratch.install_exclusive("run.json", &destination, "run.json")?
                && !existing_record(&destination, record)?
            {
                return Err(conflict());
            }
        }
        destination.sync()
    })?;
    bound(&destination, &outputs, "", &outputs)
}

fn with_export_scratch(
    destination: &Dir,
    locks: &Dir,
    lock: &str,
    copy: impl FnOnce(&Dir) -> Result<()>,
) -> Result<()> {
    let journal = format!("{lock}.scratch.json");
    recover_export_scratch(destination, locks, &journal)?;
    let temporary = format!(".export-{}", local::unique());
    if destination.stat(&temporary)?.is_some() {
        return Err(conflict());
    }
    locks.write_private_file(
        &journal,
        &canonical(&json!({"scratch": temporary, "identity": null}))?,
    )?;
    // Record the opened inode before syncing its parent. A failed sync then
    // leaves a cleanup record on either the same or a separate filesystem.
    let scratch = destination.mkdir_unsynced_data_directory(&temporary)?;
    let copied = (|| {
        locks.write_json(
            &journal,
            &json!({"scratch": temporary, "identity": scratch_identity(&scratch)?}),
        )?;
        destination.sync()?;
        copy(&scratch)
    })();
    let cleanup = (|| {
        let owned = destination.open_owned_directory(&temporary, &scratch)?;
        destination.discard_tree(&temporary, &owned)?;
        forget_export_scratch(locks, &journal)
    })();
    copied.and(cleanup)
}

fn scratch_identity(scratch: &Dir) -> Result<Value> {
    let identity = scratch.identity()?;
    Ok(json!([
        identity.st_dev.to_string(),
        identity.st_ino.to_string()
    ]))
}

fn recover_export_scratch(destination: &Dir, locks: &Dir, journal: &str) -> Result<()> {
    if locks.stat(journal)?.is_none() {
        return Ok(());
    }
    let record = local::decode(&locks.read_data(journal, 1024)?)?;
    let name = record["scratch"]
        .as_str()
        .filter(|name| name.strip_prefix(".export-").is_some_and(local::uuid))
        .ok_or_else(conflict)?;
    let expected = record.get("identity").ok_or_else(conflict)?;
    if destination.stat(name)?.is_some() {
        let scratch = directory_at(destination, name)?;
        if expected != &scratch_identity(&scratch)? {
            return Err(conflict());
        }
        destination.discard_tree(name, &scratch)?;
    } else {
        destination.sync()?;
    }
    forget_export_scratch(locks, journal)
}

fn forget_export_scratch(locks: &Dir, journal: &str) -> Result<()> {
    locks.remove_file(journal)?;
    locks.sync()
}

fn open_export(path: &Path, workspace: &Dir, run: &Dir, state: &Dir) -> Result<Dir> {
    let overlap = || Error::invalid("The export destination overlaps a data or control directory");
    let slots = ["runs", "inputs", ".enumeray"];
    for private in slots
        .map(|slot| workspace.path.join(slot))
        .iter()
        .chain([&state.path])
    {
        if private.starts_with(path) || path.starts_with(private) {
            return Err(overlap());
        }
    }

    let mut controls = Vec::new();
    for slot in slots {
        if let Some(directory) = open_workspace_directory(workspace, slot)? {
            controls.push(directory);
        }
    }
    let mut protected = vec![run, state];
    protected.extend(&controls);

    // Detect folded lookup in this workspace so creating a destination can't
    // also create a reserved slot that is currently absent.
    let case_insensitive = match open_workspace_directory(workspace, "RUNS")? {
        Some(alias) => workspace.child("runs")?.same_directory(&alias)?,
        None => false,
    };
    Dir::open_checked(path, true, |opened, next| {
        for &private in &protected {
            if opened.same_directory(private)?
                || (next.is_none() && opened.contains_directory(private)?)
            {
                return Err(overlap());
            }
        }
        if case_insensitive
            && let Some(name) = next.and_then(|name| name.to_str())
            && slots.contains(&local::folded(name).as_str())
            && opened.same_directory(workspace)?
        {
            return Err(overlap());
        }
        Ok(())
    })
}

fn open_workspace_directory(workspace: &Dir, name: &str) -> Result<Option<Dir>> {
    workspace
        .stat(name)?
        .filter(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
        .map(|_| workspace.child(name))
        .transpose()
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
        .read_data("run.json", data_tree::MAX_RUN_JSON_BYTES)
        .and_then(|bytes| local::decode(&bytes))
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

pub(crate) fn compatible(left: &Value, right: &Value) -> Result<bool> {
    let lr = required_number(left, "observation_revision").map_err(|_| conflict())?;
    let rr = required_number(right, "observation_revision").map_err(|_| conflict())?;
    if ![left, right].into_iter().all(|run| {
        !run["result"].is_null()
            && validate_observation(run).is_ok()
            && valid_finalized_observation(run)
    }) {
        return Ok(false);
    }
    if lr == rr {
        return Ok(canonical(left)? == canonical(right)?);
    }
    let (older, newer) = if lr < rr {
        (left, right)
    } else {
        (right, left)
    };
    Ok(
        (older["cancellation"] == newer["cancellation"] || migrated_cancellation(older, newer))
            && older["execution_budget"] == newer["execution_budget"]
            && observation_order(older, newer).is_ok(),
    )
}

pub(crate) fn valid_finalized_observation(observation: &Value) -> bool {
    let Some(logs_closed) = observation["logs_closed"].as_bool() else {
        return false;
    };
    let closed_recovery = observation["recovery"]["closed_at"].is_string();
    let expiry = &observation["expires_at"];
    let valid_expiry = if logs_closed || closed_recovery {
        valid_timestamp(expiry)
    } else {
        expiry.is_null()
    };
    matches!(
        (
            observation["state"].as_str(),
            observation["cancellation"].as_str()
        ),
        (
            Some("succeeded" | "failed"),
            Some("none" | "unsupported" | "superseded")
        ) | (Some("cancelled"), Some("confirmed"))
    ) && valid_timestamp(&observation["finished_at"])
        && (observation["started_at"].is_null() || valid_timestamp(&observation["started_at"]))
        && valid_expiry
}

fn valid_timestamp(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.ends_with('Z') && OffsetDateTime::parse(value, &Rfc3339).is_ok())
}

fn nullable_timestamp(value: &Value) -> bool {
    value.is_null() || valid_timestamp(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_retry_preserves_a_snapshot_with_legacy_cancellation_metadata() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let destination = parent.mkdir(&local::unique()).unwrap();
        let original: Value =
            serde_json::from_str(include_str!("../../../spec/verification/meter-run.json"))
                .unwrap();
        let mut results = Vec::new();
        for recovery in [
            Value::Null,
            json!({"reason": "execution_or_delivery", "deadline": "2026-12-11T09:00:10Z",
                   "closed_at": "2026-12-11T09:00:10Z"}),
        ] {
            let closed = !recovery.is_null();
            let mut older = original.clone();
            older["observation"]["recovery"] = recovery;
            if closed {
                older["observation"]["logs_closed"] = json!(false);
            }
            let saved = canonical(&older).unwrap();
            destination.write_json("run.json", &older).unwrap();

            let mut migrated = older.clone();
            migrated["observation"]["cancellation"] = json!("unsupported");
            let same_revision_rejected = match existing_record(&destination, &migrated) {
                Err(error) => error.code == "file_conflict",
                _ => false,
            };
            migrated["observation"]["observation_revision"] = json!(5);
            if closed {
                let mut late_log_closure = migrated.clone();
                late_log_closure["observation"]["logs_closed"] = json!(true);
                assert_eq!(
                    existing_record(&destination, &late_log_closure)
                        .unwrap_err()
                        .code,
                    "file_conflict"
                );
            }
            let migration_accepted = existing_record(&destination, &migrated).unwrap_or(false);
            let mut rewritten = migrated.clone();
            rewritten["observation"]["result"]["complete"] = json!(false);
            let changed_result_rejected = match existing_record(&destination, &rewritten) {
                Err(error) => error.code == "file_conflict",
                _ => false,
            };
            let snapshot_preserved = destination
                .read("run.json", data_tree::MAX_RUN_JSON_BYTES)
                .unwrap()
                == saved;
            results.push((
                same_revision_rejected,
                migration_accepted,
                changed_result_rejected,
                snapshot_preserved,
            ));
        }
        std::fs::remove_dir_all(&destination.path).unwrap();
        assert_eq!(results, [(true, true, true, true); 2]);
    }

    #[test]
    fn export_rejects_rewritten_final_cancellation_and_budget() {
        let record: Value =
            serde_json::from_str(include_str!("../../../spec/verification/meter-run.json"))
                .unwrap();
        let mut newer = record["observation"].clone();
        let mut older = newer.clone();
        older["logs_closed"] = json!(false);
        older["expires_at"] = Value::Null;
        newer["observation_revision"] = json!(6);
        assert!(compatible(&older, &newer).unwrap());

        let mut accepted_changes = Vec::new();
        for (old, new) in [
            ("superseded", "none"),
            ("none", "superseded"),
            ("unsupported", "none"),
            ("unsupported", "superseded"),
            ("superseded", "unsupported"),
        ] {
            older["cancellation"] = json!(old);
            newer["cancellation"] = json!(new);
            if compatible(&older, &newer).unwrap() {
                accepted_changes.push((old, new));
            }
        }
        older["cancellation"] = json!("none");
        newer["cancellation"] = json!("unsupported");
        assert!(compatible(&older, &newer).unwrap());
        newer["cancellation"] = json!("none");
        older["execution_budget"] = json!({"seconds": 120, "deadline": null, "requested_at": null});
        newer["execution_budget"] =
            json!({"seconds": 120, "deadline": "2026-12-11T09:02:07Z", "requested_at": null});
        assert_eq!(
            (accepted_changes, compatible(&older, &newer).unwrap()),
            (vec![], false)
        );
    }

    #[test]
    fn export_retry_removes_only_the_recorded_scratch() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let fixture = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let destination = fixture.mkdir("destination").unwrap();
        let locks = fixture.mkdir("export-locks").unwrap();
        let identity = destination.identity().unwrap();
        let lock = format!("{}-{}", identity.st_dev, identity.st_ino);
        let _lock = locks.lock(&lock).unwrap();
        let journal = format!("{lock}.scratch.json");
        let name = format!(".export-{}", local::unique());
        let owned = destination.mkdir(&name).unwrap();
        owned.write_private_file("partial", b"incomplete").unwrap();
        let identity = owned.identity().unwrap();
        locks
            .write_json(
                &journal,
                &serde_json::json!({
                    "scratch": name,
                    "identity": [identity.st_dev.to_string(), identity.st_ino.to_string()],
                }),
            )
            .unwrap();
        let unrelated = format!(".export-{}", local::unique());
        let user = destination.mkdir(&unrelated).unwrap();
        user.write_private_file("sentinel", b"keep").unwrap();

        with_export_scratch(&destination, &locks, &lock, |scratch| {
            scratch.write_private_file("transient-copy", b"completed retry")
        })
        .unwrap();

        let remaining = destination.names().unwrap();
        assert_eq!(user.read("sentinel", 4).unwrap(), b"keep");
        let journal_cleared = locks.stat(&journal).unwrap().is_none();
        for identity in [Value::Null, scratch_identity(&locks).unwrap()] {
            locks
                .write_json(
                    &journal,
                    &json!({"scratch": unrelated, "identity": identity}),
                )
                .unwrap();
            let unproven = with_export_scratch(&destination, &locks, &lock, |_| {
                panic!("the export must stop while a recorded scratch has no ownership proof")
            });
            assert_eq!(user.read("sentinel", 4).unwrap(), b"keep");
            assert_eq!(unproven.unwrap_err().code, "file_conflict");
        }
        std::fs::remove_dir_all(&fixture.path).unwrap();
        assert_eq!(remaining, [unrelated]);
        assert!(journal_cleared);
    }

    #[test]
    fn directory_only_preflight_respects_the_collection_deadline() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let outputs = parent.mkdir(&local::unique()).unwrap();
        outputs.mkdir("empty").unwrap();
        let directory = Entry {
            path: "empty",
            file: None,
        };
        let result = preflight(
            Some(&outputs),
            &[&directory],
            Retry::collection(Some(Instant::now())),
            || {},
        );
        std::fs::remove_dir_all(&outputs.path).unwrap();
        assert!(transfer::deadline_reached(&result.unwrap_err()));
    }

    #[test]
    fn preflight_reports_missing_and_conflicting_outputs() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let outputs = parent.mkdir(&local::unique()).unwrap();
        outputs.write_private_file("report", b"changed").unwrap();
        let directory = Entry {
            path: "empty",
            file: None,
        };
        let digest = local::hash(b"initial");
        let report = Entry {
            path: "report",
            file: Some(Fingerprint {
                size: 7,
                digest: &digest,
                blob: Some("550e8400-e29b-41d4-a716-446655440000"),
            }),
        };
        let mut missing = false;
        let result = preflight(
            Some(&outputs),
            &[&directory, &report],
            Retry::default(),
            || missing = true,
        );
        std::fs::remove_dir_all(&outputs.path).unwrap();
        assert!(missing);
        assert_eq!(result.unwrap_err().code, "file_conflict");
    }

    #[test]
    fn export_distinguishes_workspace_roots_from_an_independent_destination() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let fixture = parent.mkdir(&local::unique()).unwrap();
        let workspace = fixture.mkdir("workspace").unwrap();
        let runs = workspace.mkdir("runs").unwrap();
        let run = runs.mkdir("run").unwrap();
        let state = fixture.mkdir("state").unwrap();
        let destination_path = fixture.path.join("results");
        let destination = open_export(&destination_path, &workspace, &run, &state).unwrap();
        let reopened = Dir::open(&destination_path, false).unwrap();
        assert!(destination.same_directory(&reopened).unwrap());
        assert!(runs.contains_directory(&run).unwrap());
        assert!(!destination.contains_directory(&runs).unwrap());
        assert!(open_export(&runs.path, &workspace, &run, &state).is_err());
        std::fs::remove_dir_all(&fixture.path).unwrap();
    }
}
