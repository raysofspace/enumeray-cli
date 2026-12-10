use super::{invalid, path_text, private_directory};
use crate::{
    analysis,
    app::Failure,
    args::{Analysis, Args},
    config,
    transfers::checksum,
};
use enumeray_client::{EnumerayClient, Error};
use enumeray_contracts::{
    automation::AnalysisCollectionSummary, management::PublicationCreate, models, runs::RunState,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
};
use uuid::Uuid;

pub(super) fn verify(
    args: &Args,
    client: &EnumerayClient,
    candidate: &PublicationCreate,
    model: &str,
    fixture: &Path,
    root: &Path,
    mut check_running: impl FnMut() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let smoke = root.join("smoke");
    let uid = fs::symlink_metadata(root)?.uid();
    private_directory(&smoke, uid)?;
    let directory = smoke.join(&candidate.id);
    private_directory(&directory, uid)?;
    let saved = directory.join("analysis");
    if !saved.try_exists()? {
        prepare(args, client, candidate, model, fixture, &directory, &saved)?;
    }

    check_running()?;
    analysis::execute(
        args,
        client,
        &Analysis::Submit {
            directory: saved.clone(),
        },
    )?;
    loop {
        check_running()?;
        let status = analysis::execute(
            args,
            client,
            &Analysis::Status {
                directory: saved.clone(),
            },
        )?
        .value
        .ok_or_else(|| invalid("Smoke test status is unavailable."))?;
        match status["run"]["state"].as_str() {
            Some("succeeded") => break,
            Some("failed" | "cancelled") => {
                return Err(invalid("The published tool's smoke test did not succeed.").into());
            }
            _ => thread::sleep(super::POLL_INTERVAL),
        }
    }

    check_running()?;
    let collected = analysis::execute(
        args,
        client,
        &Analysis::Collect {
            directory: saved.clone(),
            member: Vec::new(),
            evidence_only: false,
        },
    )?
    .value
    .ok_or_else(|| invalid("Smoke test results are unavailable."))?;
    let collected: AnalysisCollectionSummary =
        serde_json::from_value(collected).map_err(Error::from)?;
    if !collected.complete || collected.scientific_state != RunState::Succeeded {
        return Err(invalid("The published tool's smoke test results are incomplete.").into());
    }
    let expected = fixture.join("expected");
    let mut actual_outputs = BTreeMap::new();
    for (name, output) in collected.outputs {
        actual_outputs.insert(name, saved.join(output.path));
    }
    for (name, output) in collected.collections {
        actual_outputs.insert(name, saved.join(output.root));
    }
    for entry in fs::read_dir(&expected)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| invalid("Smoke test output names must be UTF-8."))?;
        let actual = actual_outputs
            .remove(name)
            .ok_or_else(|| invalid(format!("Smoke test output {name:?} is missing.")))?;
        if contents(&entry.path())? != contents(&actual)? {
            return Err(invalid(format!(
                "Smoke test output {name:?} differs from its expected bytes."
            ))
            .into());
        }
    }
    if !actual_outputs.is_empty() {
        return Err(
            invalid("Smoke test produced an output missing from its expected directory.").into(),
        );
    }
    Ok(())
}

fn prepare(
    args: &Args,
    client: &EnumerayClient,
    candidate: &PublicationCreate,
    model: &str,
    fixture: &Path,
    directory: &Path,
    saved: &Path,
) -> Result<(), Failure> {
    let input = fixture.join("inputs");
    let expected = fixture.join("expected");
    if !fs::metadata(&input)?.is_dir() || !fs::metadata(&expected)?.is_dir() {
        return Err(invalid("The smoke_test directory must contain inputs/ and expected/.").into());
    }
    let parameters = input.join("parameters.json");
    let mut values = if parameters.try_exists()? {
        config::read_inputs(&parameters)?
    } else {
        json!({})
    };
    let values = values
        .as_object_mut()
        .ok_or_else(|| invalid("Smoke test parameters must be a JSON object."))?;
    let definition = &candidate.definition;
    let properties = definition.input_schema["properties"]
        .as_object()
        .ok_or_else(|| invalid("Smoke test input schema must declare properties."))?;
    let files =
        models::files::declarations(definition).map_err(|error| invalid(error.to_string()))?;
    let collections = enumeray_contracts::collections::declarations(definition, false)
        .map_err(|error| invalid(error.to_string()))?;
    for (name, property) in properties {
        if files.contains_key(name) || collections.contains_key(name) {
            if values.contains_key(name) {
                return Err(invalid(
                    "Smoke test file inputs belong in the fixture's inputs directory.",
                )
                .into());
            }
        } else if let Some(default) = property.get("default") {
            values
                .entry(name.clone())
                .or_insert_with(|| default.clone());
        }
    }
    let mut file = Vec::new();
    let mut collection = Vec::new();
    let mut media_type = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| invalid("Smoke test input names must be UTF-8."))?;
        if name == "parameters.json" {
            continue;
        }
        let path = entry.path();
        let binding = format!("{}={}", name, path_text(&path)?);
        if let Some(slot) = files.get(name) {
            file.push(binding);
            if slot.media_types.len() > 1 {
                media_type.push(format!(
                    "{name}={}",
                    super::compact::extension_media(
                        path.extension()
                            .and_then(|value| value.to_str())
                            .unwrap_or_default()
                    )
                ));
            }
        } else if collections.contains_key(name) {
            collection.push(binding);
        } else {
            return Err(invalid(format!("Undeclared smoke test input {name:?}.")).into());
        }
    }
    let effective = directory.join("parameters.json");
    config::write_private(&effective, values, true)?;
    let temporary = directory.join(format!(".prepare-{}", Uuid::new_v4()));
    analysis::execute(
        args,
        client,
        &Analysis::Init {
            model: model.into(),
            candidate: Some(candidate.id.clone()),
            directory: temporary.clone(),
            example: None,
            inputs: Some(effective),
            file,
            collection,
            collection_manifest: Vec::new(),
            media_type,
            metadata: Vec::new(),
        },
    )?;
    fs::rename(temporary, saved)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn contents(root: &Path) -> Result<BTreeMap<PathBuf, Option<(u64, String)>>, Error> {
    fn visit(
        path: &Path,
        relative: &Path,
        tree: &mut BTreeMap<PathBuf, Option<(u64, String)>>,
    ) -> Result<(), Error> {
        let kind = fs::symlink_metadata(path)?.file_type();
        let evidence = if kind.is_file() {
            Some(checksum(&mut File::open(path)?)?)
        } else if kind.is_dir() {
            None
        } else {
            return Err(invalid(
                "Smoke test requires regular files and directories.",
            ));
        };
        tree.insert(relative.to_owned(), evidence);
        if kind.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                visit(&entry.path(), &relative.join(entry.file_name()), tree)?;
            }
        }
        Ok(())
    }

    let mut tree = BTreeMap::new();
    visit(root, Path::new(""), &mut tree)?;
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_a_regular_file_at_the_tree_root() {
        let directory = tempfile::tempdir().unwrap();
        let expected = directory.path().join("expected.csv");
        let actual = directory.path().join("actual.csv");
        fs::write(&expected, b"meter_id,kwh\nM-02,143\n").unwrap();
        fs::copy(&expected, &actual).unwrap();
        assert_eq!(contents(&expected).unwrap(), contents(&actual).unwrap());
        fs::write(&actual, b"meter_id,kwh\nM-03,110\n").unwrap();
        assert_ne!(contents(&expected).unwrap(), contents(&actual).unwrap());
    }
}
