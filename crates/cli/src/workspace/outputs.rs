//! Materialize only version-pinned outputs and leave existing files intact.

use super::{
    completed, get, invalid, is_terminal,
    state::{self, OutputPin, Run},
    wait,
};
use crate::{
    app::{Completion, Failure},
    args::Args,
    collections, config, transfers,
};
use enumeray_client::{EnumerayClient, Error, resource_path};
use enumeray_contracts::{artifact_names::valid_filename, models};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

pub(super) fn collect(
    args: &Args,
    client: &EnumerayClient,
    run: &mut Run,
    hold: bool,
    export: Option<&Path>,
) -> Result<Completion, Failure> {
    let run_id = run.remote_id()?.to_string();
    let mut observed = run
        .observe(client)?
        .ok_or_else(|| invalid("Run has no confirmed acceptance."))?;
    if !is_terminal(&observed) {
        if !hold {
            return Ok(Completion {
                value: Some(run.summary(Some(observed))),
                exit: 3,
            });
        }
        observed = wait(args, client, run)?;
    }

    let provenance = get(client, &["runs", &run_id, "provenance"])?;
    let queued_cancellation = observed["state"] == "cancelled"
        && observed["result"].is_null()
        && provenance["execution"].is_null();
    if observed["result"].is_null() && !queued_cancellation {
        // Assigned terminal runs publish a result when finalization commits.
        return Ok(Completion {
            value: Some(run.summary(Some(observed))),
            exit: 3,
        });
    }

    let files = plan(client, run, &observed, &provenance)?;
    if run.record.outcome.is_some() && run.record.outputs != files {
        return Err(invalid("Retained outputs conflict with the saved run manifest.").into());
    }
    if let Some(previous) = &run.record.outcome {
        if previous["state"] != observed["state"] || previous["result"] != observed["result"] {
            return Err(invalid("Terminal outcome conflicts with the saved run.").into());
        }
    } else {
        run.record.outcome = Some(observed);
    }
    run.record.outputs = files;
    run.record.collection_complete = false;
    run.record.result_complete = Some(
        provenance["run"]["state"] == "succeeded"
            && provenance["result"]["optional_output_failures"]
                .as_object()
                .is_some_and(|failures| failures.is_empty()),
    );
    run.save()?;

    let output_root = run.path.join("outputs");
    for (name, pin) in &run.record.outputs {
        let destination = output_path(&output_root, name)?;
        materialize(client, &destination, pin)?;
    }
    run.record.collection_complete = true;
    run.save()?;

    if let Some(export) = export {
        export_files(run, export)?;
    }

    let mut summary = run.summary(None);
    summary["outputs"] = json!(run.record.outputs);
    summary["output_directory"] = json!(output_root);
    if let Some(export) = export {
        summary["export"] = json!(export);
    }
    Ok(completed(summary))
}

fn plan(
    client: &EnumerayClient,
    run: &Run,
    observed: &Value,
    provenance: &Value,
) -> Result<BTreeMap<String, OutputPin>, Error> {
    run.validate_observation(&provenance["run"])?;
    let prepared = run
        .record
        .prepared
        .as_ref()
        .ok_or_else(|| invalid("Run has no saved request."))?;
    if provenance["format_version"] != 1
        || provenance["publication"]["publication_id"] != run.record.publication_id
        || provenance["run"]["state"] != observed["state"]
        || provenance["result"] != observed["result"]
        || provenance["definition"] != serde_json::to_value(&run.record.definition)?
        || !enumeray_contracts::numeric::equivalent(
            &provenance["run"]["requested_inputs"],
            &prepared.request.inputs,
        )
        || !enumeray_contracts::numeric::equivalent(
            &provenance["run"]["effective_inputs"],
            &prepared.request.inputs,
        )
    {
        return Err(invalid(
            "Terminal provenance conflicts with the saved submission or inspected outcome.",
        ));
    }
    if observed["result"].is_null() {
        return Ok(BTreeMap::new());
    }

    let mut plan = BTreeMap::new();
    let mut names = BTreeSet::new();
    let declaration_files = models::files::output_declarations(&run.record.definition)
        .map_err(|error| invalid(error.to_string()))?;
    let result_files = observed["result"]["files"]
        .as_object()
        .ok_or_else(|| invalid("Terminal result omitted its file manifest."))?;
    let artifacts = provenance["output_artifacts"]
        .as_array()
        .ok_or_else(|| invalid("Provenance omitted output file evidence."))?;
    if artifacts.len() != result_files.len() {
        return Err(invalid(
            "Provenance is missing verified output file evidence.",
        ));
    }
    for artifact in artifacts {
        let name = artifact["name"]
            .as_str()
            .ok_or_else(|| invalid("Output omitted its declared name."))?;
        reserve_name(name, &mut names)?;
        let declaration = declaration_files
            .get(name)
            .ok_or_else(|| invalid("Provenance contains an undeclared output."))?;
        let reference: models::files::ArtifactReference = serde_json::from_value(
            result_files
                .get(name)
                .cloned()
                .ok_or_else(|| invalid("Output has no result reference."))?,
        )?;
        let size_bytes = artifact["size_bytes"]
            .as_u64()
            .filter(|size| *size <= declaration.max_bytes)
            .ok_or_else(|| invalid("Output size violates its declaration."))?;
        if artifact["artifact_id"] != reference.artifact_id.to_string()
            || !artifact["media_type"].as_str().is_some_and(|media| {
                declaration
                    .media_types
                    .iter()
                    .any(|allowed| allowed == media)
            })
            || artifact["checksum"]["algorithm"] != "sha256"
            || artifact["checksum"]["checksum_type"] != "full_object"
        {
            return Err(invalid("Output does not match the declared verified file."));
        }
        let pin = OutputPin {
            artifact_id: reference.artifact_id,
            version_id: required_text(&artifact["version_id"])?,
            size_bytes,
            checksum_sha256: required_text(&artifact["checksum"]["value"])?,
        };
        plan.insert(name.to_owned(), pin);
    }

    let declaration_collections =
        enumeray_contracts::collections::declarations(&run.record.definition, true)
            .map_err(|error| invalid(error.to_string()))?;
    let result_collections = observed["result"]["collections"].as_object();
    let output_collections = provenance["output_collections"].as_array();
    if output_collections.map_or(0, Vec::len) != result_collections.map_or(0, serde_json::Map::len)
    {
        return Err(invalid(
            "Provenance is missing verified output collection evidence.",
        ));
    }
    for pinned in output_collections.into_iter().flatten() {
        let name = pinned["name"]
            .as_str()
            .ok_or_else(|| invalid("Output collection omitted its declared name."))?;
        reserve_name(name, &mut names)?;
        let declaration = declaration_collections
            .get(name)
            .ok_or_else(|| invalid("Provenance contains an undeclared output collection."))?;
        let reference = result_collections
            .and_then(|items| items.get(name))
            .and_then(enumeray_contracts::collections::reference)
            .ok_or_else(|| invalid("Output collection has no valid result reference."))?;
        let (collection, members) = collections::manifest(client, reference)?;
        if pinned["collection_id"] != reference.to_string()
            || pinned["manifest_digest"].as_str() != collection.manifest_digest.as_deref()
            || pinned["member_count"].as_u64() != Some(members.len() as u64)
            || !declaration.permits(
                &members
                    .iter()
                    .map(|member| member.member.clone())
                    .collect::<Vec<_>>(),
            )
        {
            return Err(invalid(
                "Output collection conflicts with its sealed provenance.",
            ));
        }
        for member in members {
            let pin = OutputPin {
                artifact_id: member.artifact_id,
                version_id: member.version_id,
                size_bytes: member.member.size_bytes,
                checksum_sha256: member.member.checksum_sha256,
            };
            plan.insert(format!("{name}/{}", member.member.path), pin);
        }
    }
    Ok(plan)
}

fn required_text(value: &Value) -> Result<String, Error> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid("Output omitted its verified version or checksum."))
}

fn reserve_name(name: &str, names: &mut BTreeSet<String>) -> Result<(), Error> {
    if !valid_filename(name)
        || name.eq_ignore_ascii_case("run.json")
        || !names.insert(name.to_lowercase())
    {
        return Err(invalid(
            "Share declares a reserved or conflicting output filename.",
        ));
    }
    Ok(())
}

fn output_path(root: &Path, name: &str) -> Result<PathBuf, Error> {
    if !enumeray_contracts::collections::valid_path(name) {
        return Err(invalid("Output manifest contains an unsafe path."));
    }
    let mut parent = root.to_path_buf();
    for component in Path::new(name)
        .parent()
        .expect("relative output path")
        .components()
    {
        parent.push(component);
        state::make_directory(&parent, true)?;
    }
    Ok(root.join(name))
}

fn verify(path: &Path, pin: &OutputPin) -> Result<(), Error> {
    state::regular_file(path)?;
    let (size, checksum) = transfers::checksum(&mut File::open(path)?)?;
    if size != pin.size_bytes || checksum != pin.checksum_sha256 {
        return Err(invalid(format!(
            "Existing output conflicts with verified bytes at {}. Move it before retrying collection.",
            path.display()
        )));
    }
    Ok(())
}

fn materialize(client: &EnumerayClient, path: &Path, pin: &OutputPin) -> Result<(), Error> {
    if !state::exists(path)? {
        transfers::download(
            client,
            &resource_path(&["artifacts", &pin.artifact_id.to_string(), "content"])?,
            path,
            Some((
                pin.size_bytes,
                pin.checksum_sha256.clone(),
                pin.version_id.clone(),
            )),
        )
        .map_err(transfers::download_authorization_hint)?;
    }
    verify(path, pin)
}

fn export_files(run: &Run, root: &Path) -> Result<(), Error> {
    let root = safe_directory(root)?;
    if root.starts_with(&run.path) {
        return Err(invalid("Export must be outside the canonical run folder."));
    }
    for (name, pin) in &run.record.outputs {
        let target = root.join(name);
        safe_directory(target.parent().expect("relative output path"))?;
        if !state::exists(&target)? {
            export_file(&run.path.join("outputs").join(name), &target, pin)?;
        }
        verify(&target, pin)?;
    }
    let source = run.path.join("run.json");
    let target = root.join("run.json");
    if state::exists(&target)? {
        state::regular_file(&target)?;
        if transfers::checksum(&mut File::open(&source)?)?
            != transfers::checksum(&mut File::open(&target)?)?
        {
            return Err(invalid("Export already contains a different run.json."));
        }
    } else {
        let bytes = fs::read(source)?;
        config::write_private_bytes(&target, &bytes, false)?;
    }
    Ok(())
}

fn export_file(source: &Path, target: &Path, pin: &OutputPin) -> Result<(), Error> {
    let temporary = target
        .parent()
        .expect("export path")
        .join(format!(".enumeray-export-{}", Uuid::new_v4()));
    let result = (|| {
        let evidence = super::inputs::copy_file(source, &temporary, pin.size_bytes)?;
        if evidence != (pin.size_bytes, pin.checksum_sha256.clone()) {
            return Err(invalid("Canonical output changed before export."));
        }
        fs::hard_link(&temporary, target)?;
        File::open(target.parent().expect("export path"))?.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_file(temporary);
    result
}

fn safe_directory(path: &Path) -> Result<PathBuf, Error> {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component),
            Component::CurDir => (),
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(entry) => {
                current.push(entry);
                state::make_directory(&current, false)?;
            }
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_conflicting_output_and_keeps_existing_bytes() {
        let root = tempfile::tempdir().unwrap();
        let correct = root.path().join("correct");
        let target = root.path().join("target");
        fs::write(&correct, b"expected").unwrap();
        let (size_bytes, checksum_sha256) =
            transfers::checksum(&mut File::open(&correct).unwrap()).unwrap();
        let pin = OutputPin {
            artifact_id: Uuid::new_v4(),
            version_id: "one-version".into(),
            size_bytes,
            checksum_sha256,
        };
        fs::write(&target, b"conflict").unwrap();
        assert!(verify(&target, &pin).is_err());
        assert!(export_file(&correct, &target, &pin).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"conflict");
        fs::remove_file(&target).unwrap();
        export_file(&correct, &target, &pin).unwrap();
        verify(&target, &pin).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_collection_destination_symlink_components() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("nested")).unwrap();
        assert!(output_path(root.path(), "nested/created/result.csv").is_err());
        assert!(!outside.path().join("created").exists());
    }
}
