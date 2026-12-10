use super::invalid;
use enumeray_client::Error;
use enumeray_contracts::{
    logs::LogFileDeclaration,
    models::{
        MAX_IMPORT_BYTES, ModelMetadata, ParsedPublication, PublicationExecution,
        ScientificDefinition, parse_author_document,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const DEFAULT_FILE_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_COLLECTION_MEMBERS: u32 = 4096;
const DEFAULT_COLLECTION_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compact {
    schema_version: u32,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    runtime: Option<Runtime>,
    entrypoint: String,
    source: Vec<String>,
    #[serde(default)]
    inputs: Inputs,
    #[serde(default)]
    outputs: BTreeMap<String, Slot>,
    #[serde(default)]
    hooks: Option<Hooks>,
    #[serde(default)]
    smoke_test: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Runtime {
    python: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hooks {
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetch: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    #[serde(default)]
    files: BTreeMap<String, Slot>,
    #[serde(default)]
    collections: BTreeMap<String, Slot>,
    #[serde(default)]
    parameters: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    kind: Option<SlotKind>,
    label: Option<String>,
    media_type: Option<String>,
    #[serde(default)]
    media_types: Vec<String>,
    #[serde(default)]
    accept: Vec<String>,
    #[serde(default)]
    required: bool,
    max_bytes: Option<u64>,
    max_members: Option<u32>,
    max_total_bytes: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SlotKind {
    File,
    Directory,
}

pub(super) fn read_document(path: &Path) -> Result<(Vec<u8>, Value), Error> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("publication.json must be a regular file."));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_IMPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let document = parse_author_document(&bytes).map_err(|error| invalid(error.to_string()))?;
    Ok((bytes, document))
}

impl Compact {
    pub(super) fn parse(document: Value) -> Result<Self, Error> {
        let manifest: Self = serde_json::from_value(document)
            .map_err(|error| invalid(format!("Invalid publication.json: {error}")))?;
        if manifest.schema_version != 1 {
            return Err(invalid("Unsupported publication.json schema_version."));
        }
        if manifest.source.is_empty() {
            return Err(invalid(
                "publication.json source must list the entrypoint and its dependencies.",
            ));
        }
        if let Some(runtime) = &manifest.runtime {
            let minor = runtime.python.strip_prefix("3.").unwrap_or_default();
            if minor.parse::<u16>().is_err()
                || !minor.bytes().all(|byte| byte.is_ascii_digit())
                || minor.len() > 1 && minor.starts_with('0')
            {
                return Err(invalid(
                    "runtime.python must be a Python 3 major.minor version.",
                ));
            }
        }
        manifest.sources()?;
        project_path(&manifest.entrypoint)?;
        for hook in manifest.hook_paths() {
            project_path(hook)?;
        }
        Ok(manifest)
    }

    pub(super) fn sources(&self) -> Result<Vec<PathBuf>, Error> {
        let mut paths = BTreeSet::from([PathBuf::from("publication.json")]);
        for source in &self.source {
            paths.insert(project_path(source)?);
        }
        if let Some(smoke_test) = &self.smoke_test {
            paths.insert(project_path(smoke_test)?);
        }
        Ok(paths.into_iter().collect())
    }

    fn hook_paths(&self) -> impl Iterator<Item = &str> {
        self.hooks.iter().flat_map(|hooks| {
            [
                Some(hooks.status.as_str()),
                hooks.cancel.as_deref(),
                hooks.fetch.as_deref(),
            ]
            .into_iter()
            .flatten()
        })
    }

    pub(super) fn check_installation(&self, release: &Path) -> Result<(), Error> {
        check_file(release, &self.entrypoint, self.runtime.is_none())?;
        for hook in self.hook_paths() {
            check_file(release, hook, true)?;
        }
        Ok(())
    }

    pub(super) fn smoke_test(&self) -> Option<&str> {
        self.smoke_test.as_deref()
    }

    pub(super) fn normalize(
        self,
        model_id: String,
        name_override: Option<&str>,
    ) -> Result<ParsedPublication, Error> {
        let mut input_schema = self.inputs.parameters.unwrap_or_else(empty_schema);
        if input_schema["type"] != "object"
            || input_schema["additionalProperties"] != false
            || !input_schema["properties"].is_object()
            || input_schema.get("x-enumeray-file-workspace").is_some()
        {
            return Err(invalid(
                "inputs.parameters must declare a closed JSON Schema object with properties.",
            ));
        }
        let properties = input_schema["properties"]
            .as_object()
            .expect("checked above");
        if properties.values().any(|property| {
            property.get("x-enumeray-file").is_some()
                || property.get("x-enumeray-collection").is_some()
        }) {
            return Err(invalid(
                "Declare file and directory inputs outside inputs.parameters.",
            ));
        }
        let mut input_names = BTreeSet::new();
        let mut output_names = BTreeSet::new();
        let mut output_schema = empty_schema();
        for (name, slot) in self.inputs.files {
            if slot.kind.is_some_and(|kind| kind != SlotKind::File) {
                return Err(invalid("inputs.files must declare files."));
            }
            add_slot(
                &mut input_schema,
                &mut input_names,
                &name,
                &slot,
                SlotKind::File,
                true,
            )?;
        }
        for (name, slot) in self.inputs.collections {
            if slot.kind.is_some_and(|kind| kind != SlotKind::Directory) {
                return Err(invalid("inputs.collections must declare directories."));
            }
            add_slot(
                &mut input_schema,
                &mut input_names,
                &name,
                &slot,
                SlotKind::Directory,
                true,
            )?;
        }
        for (name, slot) in self.outputs {
            add_slot(
                &mut output_schema,
                &mut output_names,
                &name,
                &slot,
                slot.kind.unwrap_or(SlotKind::File),
                false,
            )?;
        }
        let mut workspace = json!({"version": 1});
        let runtime_identity = match self.runtime {
            Some(runtime) => {
                let identity = format!("enumeray-filesystem:python{}", runtime.python);
                workspace["python"] = json!(runtime.python);
                identity
            }
            None => "enumeray-filesystem:executable".into(),
        };
        let mut log_files = BTreeMap::new();
        if let Some(hooks) = self.hooks {
            workspace["hooks"] = json!(hooks);
            for (name, path) in [
                ("external_stdout", "logs/stdout"),
                ("external_stderr", "logs/stderr"),
            ] {
                log_files.insert(name.into(), LogFileDeclaration { path: path.into() });
            }
        }
        input_schema["x-enumeray-file-workspace"] = workspace;
        let publication = ParsedPublication {
            definition: ScientificDefinition {
                contract_version: 1,
                model_identity: model_id.clone(),
                wrapper_identity: "enumeray-filesystem:v1".into(),
                runtime_identity,
                wrapper_protocol_version: 1,
                dataset_identities: Vec::new(),
                input_schema,
                output_schema,
                examples: Vec::new(),
                log_files,
            },
            model: ModelMetadata {
                id: model_id,
                name: name_override.map(str::to_owned).unwrap_or(self.name),
                description: self.description,
            },
            execution: PublicationExecution {
                entrypoint: vec![self.entrypoint],
                ..PublicationExecution::default()
            },
        };
        publication
            .validate()
            .map_err(|error| invalid(error.to_string()))?;
        Ok(publication)
    }
}

fn project_path(value: &str) -> Result<PathBuf, Error> {
    if value.contains('\\')
        || value
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.chars().any(char::is_control))
    {
        return Err(invalid(
            "Source, entrypoint, and hook paths must be relative to the project.",
        ));
    }
    Ok(PathBuf::from(value))
}

fn check_file(release: &Path, path: &str, executable: bool) -> Result<(), Error> {
    let path = project_path(path)?;
    let metadata = fs::symlink_metadata(release.join(&path)).map_err(|_| {
        invalid(format!(
            "{} must be included in the declared source.",
            path.display()
        ))
    })?;
    if !metadata.is_file() || executable && metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid(format!(
            "{} must be a {}regular file in the release.",
            path.display(),
            if executable { "executable " } else { "" },
        )));
    }
    Ok(())
}

fn empty_schema() -> Value {
    json!({"type": "object", "additionalProperties": false, "properties": {}})
}

fn add_slot(
    schema: &mut Value,
    names: &mut BTreeSet<String>,
    name: &str,
    slot: &Slot,
    kind: SlotKind,
    input: bool,
) -> Result<(), Error> {
    if name.len() > 128
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || name.ends_with('.')
        || input && name.eq_ignore_ascii_case("parameters.json")
        || !input && name.eq_ignore_ascii_case("run.json")
    {
        return Err(invalid(format!("Invalid file or directory name {name:?}.")));
    }
    if !names.insert(name.to_ascii_lowercase()) || schema["properties"].get(name).is_some() {
        return Err(invalid(format!("Duplicate input or output slot {name:?}.")));
    }
    let media_types = allowed_media(name, slot, kind)?;
    let mut property = match kind {
        SlotKind::File if slot.max_members.is_none() && slot.max_total_bytes.is_none() => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"artifact_id": {"type": "string"}},
            "required": ["artifact_id"],
            "x-enumeray-file": {
                "media_types": media_types,
                "max_bytes": slot.max_bytes.unwrap_or(DEFAULT_FILE_BYTES)
            }
        }),
        SlotKind::File => return Err(invalid("File slots do not support directory limits.")),
        SlotKind::Directory => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"collection_id": {"type": "string"}},
            "required": ["collection_id"],
            "x-enumeray-collection": {
                "media_types": media_types,
                "max_members": slot.max_members.unwrap_or(DEFAULT_COLLECTION_MEMBERS),
                "max_file_bytes": slot.max_bytes.unwrap_or(DEFAULT_FILE_BYTES),
                "max_total_bytes": slot.max_total_bytes.unwrap_or(DEFAULT_COLLECTION_BYTES)
            }
        }),
    };
    if let Some(label) = &slot.label {
        property["title"] = json!(label);
    }
    if !slot.accept.is_empty() {
        property["x-enumeray-accept"] = json!(slot.accept);
    }
    schema["properties"][name] = property;
    if slot.required {
        if schema.get("required").is_none() {
            schema["required"] = json!([]);
        }
        schema["required"]
            .as_array_mut()
            .ok_or_else(|| invalid("inputs.parameters.required must be an array."))?
            .push(json!(name));
    }
    Ok(())
}

fn allowed_media(name: &str, slot: &Slot, kind: SlotKind) -> Result<Vec<String>, Error> {
    if let Some(media_type) = &slot.media_type {
        if !slot.media_types.is_empty() {
            return Err(invalid("Choose media_type or media_types for each slot."));
        }
        return Ok(vec![media_type.clone()]);
    }
    if !slot.media_types.is_empty() {
        return Ok(slot.media_types.clone());
    }
    if !slot.accept.is_empty() {
        return slot
            .accept
            .iter()
            .map(|value| {
                if let Some(extension) = value.strip_prefix('.') {
                    Ok(extension_media(extension).into())
                } else if enumeray_contracts::media::valid_media_type(value) {
                    Ok(value.clone())
                } else {
                    Err(invalid(format!(
                        "Invalid accepted extension or media type {value:?}."
                    )))
                }
            })
            .collect::<Result<BTreeSet<String>, Error>>()
            .map(|media| media.into_iter().collect());
    }
    let media_type = match kind {
        SlotKind::File => name
            .rsplit_once('.')
            .map(|(_, extension)| extension_media(extension)),
        SlotKind::Directory => None,
    };
    Ok(vec![
        media_type.unwrap_or("application/octet-stream").into(),
    ])
}

pub(super) fn extension_media(extension: &str) -> &'static str {
    match extension.to_ascii_lowercase().as_str() {
        "csv" => "text/csv",
        "json" => "application/json",
        "txt" => "text/plain",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub(super) fn project_id(project: &Path) -> String {
    let mut id = String::new();
    for token in project
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
    {
        if !id.is_empty() {
            id.push('-');
        }
        id.push_str(&token.to_ascii_lowercase());
    }
    if !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase) {
        id.insert_str(0, "model-");
    }
    id.truncate(51);
    id.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use enumeray_contracts::models::files;

    #[test]
    fn external_hooks_publish_the_conventional_log_paths() {
        let document = json!({
            "schema_version": 1,
            "name": "Scheduled job",
            "entrypoint": "run",
            "source": ["run", "status", "cancel"],
            "hooks": {"status": "status", "cancel": "cancel"}
        });
        let normalized = Compact::parse(document)
            .unwrap()
            .normalize("scheduled-job".into(), None)
            .unwrap();
        assert_eq!(
            normalized.definition.log_files["external_stdout"].path,
            "logs/stdout"
        );
        assert_eq!(
            normalized.definition.log_files["external_stderr"].path,
            "logs/stderr"
        );
    }

    #[test]
    fn normalizes_meter_manifest_and_reserves_parameter_filename() {
        let document = json!({
            "schema_version": 1,
            "name": "Meter readings check",
            "runtime": {"python": "3.12"},
            "entrypoint": "run.py",
            "source": ["run.py"],
            "inputs": {
                "files": {"readings.csv": {"accept": [".csv"], "required": true}},
                "parameters": {
                    "type": "object",
                    "properties": {"max_kwh": {"type": "number", "minimum": 0, "default": 100}},
                    "additionalProperties": false
                }
            },
            "outputs": {"exceptions.csv": {"media_type": "text/csv", "required": true}}
        });
        let normalized = Compact::parse(document.clone())
            .unwrap()
            .normalize("meter-check".into(), None)
            .unwrap();
        assert_eq!(
            normalized.definition.runtime_identity,
            "enumeray-filesystem:python3.12"
        );
        assert_eq!(
            normalized.definition.input_schema["properties"]["max_kwh"]["default"],
            100
        );
        assert_eq!(
            files::declarations(&normalized.definition).unwrap()["readings.csv"].media_types,
            ["text/csv"]
        );
        assert!(
            files::output_declarations(&normalized.definition)
                .unwrap()
                .contains_key("exceptions.csv")
        );
        let mut bad = document.clone();
        bad["inputs"]["files"]["Parameters.json"] = json!({});
        assert!(
            Compact::parse(bad)
                .unwrap()
                .normalize("meter-check".into(), None)
                .is_err()
        );
        let mut bad = document;
        bad["outputs"]["Run.json"] = json!({});
        assert!(
            Compact::parse(bad)
                .unwrap()
                .normalize("meter-check".into(), None)
                .is_err()
        );
    }
}
