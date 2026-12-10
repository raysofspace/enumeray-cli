//! Effective parameters, immutable input snapshots, and submission recovery.

use super::{
    get, invalid,
    state::{self, InputPin, Record, Run},
};
use crate::{
    collections, config,
    transfers::{self, UploadOperation},
};
use enumeray_client::{
    EnumerayClient, Error, PreparedRun, RunPurpose, RunSubmission, UploadChecksum, UploadRequest,
};
use enumeray_contracts::{
    artifact_names::valid_filename,
    collections::{
        CollectionDeclaration, DeclaredMember, MemberSpec, valid_path, validate_members,
    },
    models::{self, ScientificDefinition, files::FileDeclaration},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
};
use uuid::Uuid;

const PARAMETERS: &str = "parameters.json";

pub(super) struct Template {
    pub defaults: Value,
    pub required_parameters: Vec<String>,
    pub required_files: Vec<String>,
    pub required_collections: Vec<String>,
}

struct Schema<'a> {
    properties: &'a Map<String, Value>,
    required: BTreeSet<&'a str>,
    files: BTreeMap<String, FileDeclaration>,
    collections: BTreeMap<String, CollectionDeclaration>,
}

impl<'a> Schema<'a> {
    fn new(definition: &'a ScientificDefinition) -> Result<Self, Error> {
        let properties = definition.input_schema["properties"]
            .as_object()
            .ok_or_else(|| invalid("This share requires named inputs in an object schema."))?;
        let required = definition.input_schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<BTreeSet<_>>();
        let files =
            models::files::declarations(definition).map_err(|error| invalid(error.to_string()))?;
        let collections = enumeray_contracts::collections::declarations(definition, false)
            .map_err(|error| invalid(error.to_string()))?;
        let mut names = BTreeSet::new();
        for name in files.keys().chain(collections.keys()) {
            if !valid_filename(name)
                || name.eq_ignore_ascii_case(PARAMETERS)
                || !names.insert(name.to_lowercase())
            {
                return Err(invalid(
                    "Share declares a reserved or conflicting input filename.",
                ));
            }
        }
        Ok(Self {
            properties,
            required,
            files,
            collections,
        })
    }

    fn scalar(&self, name: &str) -> bool {
        self.properties.contains_key(name)
            && !self.files.contains_key(name)
            && !self.collections.contains_key(name)
    }

    fn defaults(&self) -> Map<String, Value> {
        self.properties
            .iter()
            .filter(|(name, _)| self.scalar(name))
            .filter_map(|(name, schema)| {
                schema
                    .get("default")
                    .map(|value| (name.clone(), value.clone()))
            })
            .collect()
    }
}

pub(super) fn template(definition: &ScientificDefinition) -> Result<Template, Error> {
    let schema = Schema::new(definition)?;
    let defaults = schema.defaults();
    Ok(Template {
        required_parameters: schema
            .required
            .iter()
            .copied()
            .filter(|name| schema.scalar(name) && !defaults.contains_key(*name))
            .map(str::to_owned)
            .collect(),
        required_files: schema
            .required
            .iter()
            .copied()
            .filter(|name| schema.files.contains_key(*name))
            .map(str::to_owned)
            .collect(),
        required_collections: schema
            .required
            .iter()
            .copied()
            .filter(|name| schema.collections.contains_key(*name))
            .map(str::to_owned)
            .collect(),
        defaults: Value::Object(defaults),
    })
}

pub(super) struct Request {
    pub parameters: Value,
    bindings: BTreeMap<String, Binding>,
}

enum Binding {
    File(FileDeclaration),
    Collection(CollectionDeclaration),
}

pub(super) fn read(
    definition: &ScientificDefinition,
    directory: Option<&Path>,
    overrides: &[String],
) -> Result<Request, Error> {
    let schema = Schema::new(definition)?;
    let mut parameters = schema.defaults();
    let mut bindings = BTreeMap::new();
    if let Some(directory) = directory {
        state::real_directory(directory)?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let os_name = entry.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| invalid("Input filenames must be UTF-8."))?;
            if name == PARAMETERS {
                state::regular_file(&entry.path())?;
                let supplied = config::read_inputs(&entry.path())?;
                let supplied = supplied
                    .as_object()
                    .ok_or_else(|| invalid("parameters.json must contain a JSON object."))?;
                for (key, value) in supplied {
                    if !schema.scalar(key) {
                        return Err(invalid(format!("Undeclared input parameter {key}.")));
                    }
                    parameters.insert(key.clone(), value.clone());
                }
            } else if let Some(declaration) = schema.files.get(name) {
                state::regular_file(&entry.path())?;
                bindings.insert(name.to_owned(), Binding::File(declaration.clone()));
            } else if let Some(declaration) = schema.collections.get(name) {
                state::real_directory(&entry.path())?;
                bindings.insert(name.to_owned(), Binding::Collection(declaration.clone()));
            } else {
                return Err(invalid(format!(
                    "Undeclared input file or directory {name}."
                )));
            }
        }
    }

    for assignment in overrides {
        let (key, json) = assignment
            .split_once('=')
            .ok_or_else(|| invalid("Use --set KEY=JSON to override a parameter."))?;
        if !schema.scalar(key) {
            return Err(invalid(format!("Undeclared input parameter {key}.")));
        }
        let value = models::parse_inputs(json.as_bytes())
            .map_err(|error| invalid(format!("Parameter {key}: {error}")))?;
        parameters.insert(key.to_owned(), value);
    }

    // The real references are assigned by the verified upload API after the
    // immutable snapshot exists. Validate all local values and slots first.
    let mut provisional = parameters.clone();
    for (name, binding) in &bindings {
        let id = Uuid::new_v4();
        let value = match binding {
            Binding::File(_) => json!({"artifact_id":id}),
            Binding::Collection(_) => json!({"collection_id":id}),
        };
        provisional.insert(name.clone(), value);
    }
    models::validate_inputs(definition, &Value::Object(provisional))
        .map_err(|error| invalid(error.to_string()))?;
    Ok(Request {
        parameters: Value::Object(parameters),
        bindings,
    })
}

pub(super) fn freeze(
    folder: &Path,
    record: &mut Record,
    source: Option<&Path>,
    request: Request,
) -> Result<(), Error> {
    let snapshot = folder.join("inputs");
    state::write(&snapshot.join(PARAMETERS), &request.parameters, false)?;
    for (name, binding) in request.bindings {
        let source = source
            .ok_or_else(|| invalid("Input directory is missing."))?
            .join(&name);
        let destination = snapshot.join(&name);
        let pin = match binding {
            Binding::File(declaration) => {
                let (size_bytes, checksum_sha256) =
                    copy_file(&source, &destination, declaration.max_bytes)?;
                let media_type = media_type(&name, &declaration.media_types)?;
                InputPin::File {
                    size_bytes,
                    checksum_sha256,
                    media_type,
                }
            }
            Binding::Collection(declaration) => InputPin::Collection {
                members: copy_collection(&source, &destination, &declaration)?,
            },
        };
        record.inputs.insert(name, pin);
    }
    Ok(())
}

pub(super) fn copy_file(
    source: &Path,
    destination: &Path,
    limit: u64,
) -> Result<(u64, String), Error> {
    let metadata = state::regular_file(source)?;
    if metadata.len() > limit {
        return Err(invalid(format!(
            "File exceeds its byte limit at {}.",
            source.display()
        )));
    }
    let input = File::open(source)?;
    let opened = input.metadata()?;
    if !opened.is_file() || opened.len() != metadata.len() {
        return Err(invalid("Input file changed while opening it."));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return Err(invalid("Input file identity changed while opening it."));
        }
    }
    let mut input = input.take(limit.saturating_add(1));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(destination)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > limit {
            return Err(invalid("Input file exceeds its byte limit."));
        }
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    if size != opened.len() || input.get_ref().metadata()?.modified()? != opened.modified()? {
        return Err(invalid("Input file changed while creating the snapshot."));
    }
    output.sync_all()?;
    let checksum =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash.finalize());
    Ok((size, checksum))
}

fn copy_collection(
    source: &Path,
    destination: &Path,
    declaration: &CollectionDeclaration,
) -> Result<Vec<MemberSpec>, Error> {
    state::real_directory(source)?;
    state::make_directory(destination, true)?;
    let mut pending = vec![source.to_path_buf()];
    let mut directories = vec![destination.to_path_buf()];
    let mut members = Vec::new();
    let mut entries = 0;
    let mut size = 0;
    while let Some(directory) = pending.pop() {
        state::real_directory(&directory)?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            entries += 1;
            if entries > 100_000 {
                return Err(invalid("Collection directory traversal exceeds its bound."));
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(source)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| invalid("Collection paths must be UTF-8."))?;
            if !valid_path(relative) {
                return Err(invalid("Collection contains an unsafe path."));
            }
            let target = destination.join(relative);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                state::make_directory(&target, true)?;
                directories.push(target);
                pending.push(path);
            } else if kind.is_file() {
                if members.len() >= declaration.max_members as usize {
                    return Err(invalid("Collection exceeds its member limit."));
                }
                let media_type = media_type(relative, &declaration.media_types)?;
                let (size_bytes, checksum_sha256) = copy_file(
                    &path,
                    &target,
                    declaration
                        .max_file_bytes
                        .min(declaration.max_total_bytes - size),
                )?;
                size += size_bytes;
                members.push(MemberSpec {
                    path: relative.to_owned(),
                    media_type,
                    scientific_metadata: json!({}),
                    size_bytes,
                    checksum_sha256,
                });
            } else {
                return Err(invalid(
                    "Collection contains a symlink or a non-regular file.",
                ));
            }
        }
    }
    members.sort_by(|first, second| first.path.cmp(&second.path));
    validate_members(&members).map_err(|error| invalid(error.to_string()))?;
    for directory in directories.into_iter().rev() {
        File::open(directory)?.sync_all()?;
    }
    Ok(members)
}

fn media_type(path: &str, allowed: &[String]) -> Result<String, Error> {
    if let [only] = allowed {
        return Ok(only.clone());
    }
    let extension = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let inferred = match extension.as_str() {
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "txt" => "text/plain",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    };
    allowed
        .iter()
        .find(|media| media.as_str() == inferred)
        .cloned()
        .ok_or_else(|| invalid(format!("Cannot select an allowed media type for {path}.")))
}

pub(super) fn submit(client: &EnumerayClient, run: &mut Run) -> Result<(), Error> {
    if run.record.receipt.is_some() {
        return Ok(());
    }
    if run.record.prepared.is_none() {
        let current = get(client, &["models", &run.record.share])?;
        if current["current_publication_id"] != run.record.publication_id {
            return Err(invalid(
                "The share's current version changed. Start a new submission to select it.",
            ));
        }
        let keys = run.record.inputs.keys().cloned().collect::<Vec<_>>();
        for (index, name) in keys.iter().enumerate() {
            if !run.record.uploaded.contains_key(name) {
                let reference = upload(client, run, index, name, &run.record.inputs[name])?;
                run.record.uploaded.insert(name.clone(), reference);
                run.save()?;
            }
        }
        let request = run.record.request_inputs()?;
        models::validate_inputs(&run.record.definition, &request)
            .map_err(|error| invalid(error.to_string()))?;
        run.record.prepared = Some(PreparedRun {
            schema_version: 1,
            api_url: run.record.api_url.clone(),
            user_id: run.record.user_id,
            idempotency_key: run.record.idempotency_key.to_string(),
            request: RunSubmission {
                publication_delegation_id: None,
                purpose: RunPurpose::Standard,
                model_id: run.record.share.clone(),
                expected_publication_id: run.record.publication_id.clone(),
                inputs: request,
            },
        });
        run.save()?;
    }
    let prepared = run
        .record
        .prepared
        .as_ref()
        .expect("prepared before submit");
    let receipt = client.submit(prepared)?;
    run.record.check_receipt(&receipt)?;
    run.record.receipt = Some(receipt);
    run.save()
}

fn upload(
    client: &EnumerayClient,
    run: &Run,
    index: usize,
    name: &str,
    pin: &InputPin,
) -> Result<Value, Error> {
    if !valid_filename(name) || name.eq_ignore_ascii_case(PARAMETERS) {
        return Err(invalid("Saved input file has an unsafe name."));
    }
    let source = run.path.join("inputs").join(name);
    let operation = run.upload_state(index);
    match pin {
        InputPin::File {
            size_bytes,
            checksum_sha256,
            media_type,
        } => {
            if !state::exists(&operation)? {
                let request = UploadOperation {
                    schema_version: 1,
                    api_url: run.record.api_url.clone(),
                    user_id: run.record.user_id,
                    source: source.clone(),
                    idempotency_key: Uuid::new_v4().to_string(),
                    request: UploadRequest {
                        logical_name: name.to_owned(),
                        media_type: media_type.clone(),
                        scientific_metadata: json!({}),
                        expected_size_bytes: *size_bytes,
                        checksum: UploadChecksum {
                            algorithm: "sha256".into(),
                            checksum_type: "full_object".into(),
                            value: checksum_sha256.clone(),
                        },
                    },
                    reservation: None,
                    version_id: None,
                    multipart: None,
                };
                state::write(&operation, &request, false)?;
            }
            let saved: UploadOperation = state::read(&operation)?;
            if saved.source != source
                || saved.user_id != run.record.user_id
                || saved.api_url != run.record.api_url
                || saved.request.logical_name != name
                || saved.request.media_type != *media_type
                || saved.request.expected_size_bytes != *size_bytes
                || saved.request.checksum.value != *checksum_sha256
            {
                return Err(invalid(
                    "Saved upload operation conflicts with the frozen input.",
                ));
            }
            let receipt = transfers::resume(client, &operation)?;
            let artifact_id = receipt["artifact_id"]
                .as_str()
                .ok_or_else(|| invalid("Upload omitted the input artifact ID."))?;
            Ok(json!({"artifact_id":artifact_id}))
        }
        InputPin::Collection { members } => {
            if !state::exists(&operation.join("operation.json"))? {
                let declared = members
                    .iter()
                    .map(|member| DeclaredMember {
                        path: member.path.clone(),
                        media_type: member.media_type.clone(),
                        scientific_metadata: member.scientific_metadata.clone(),
                    })
                    .collect::<Vec<_>>();
                let specification = operation.with_extension("members.json");
                state::write(&specification, &declared, state::exists(&specification)?)?;
                collections::prepare(
                    client,
                    None,
                    Some(&specification),
                    Some(&source),
                    name,
                    None,
                    &operation,
                    false,
                )?;
            }
            let retained: Vec<MemberSpec> = collections::read(&operation.join("manifest.json"))?;
            if serde_json::to_value(&retained)? != serde_json::to_value(members)? {
                return Err(invalid("Collection changed after its input snapshot."));
            }
            let receipt = collections::resume(client, &operation)?;
            let collection_id = receipt["collection_id"]
                .as_str()
                .ok_or_else(|| invalid("Upload omitted the input collection ID."))?;
            Ok(json!({"collection_id":collection_id}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn definition() -> ScientificDefinition {
        ScientificDefinition {
            contract_version: 1,
            model_identity: "demo".into(),
            wrapper_identity: "demo".into(),
            runtime_identity: "demo".into(),
            wrapper_protocol_version: 1,
            dataset_identities: Vec::new(),
            input_schema: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "max_kwh":{"type":"number","minimum":0,"default":100}
                }
            }),
            output_schema: json!({"type":"object","additionalProperties":false}),
            examples: Vec::new(),
            log_files: BTreeMap::new(),
        }
    }

    #[test]
    fn materializes_defaults_and_only_overrides_declared_parameters() {
        let definition = definition();
        assert_eq!(
            read(&definition, None, &[]).unwrap().parameters,
            json!({"max_kwh":100})
        );
        assert_eq!(
            read(
                &definition,
                None,
                &["max_kwh=120".into(), "max_kwh=125.5".into()]
            )
            .unwrap()
            .parameters,
            json!({"max_kwh":125.5})
        );
        assert!(read(&definition, None, &["other=10".into()]).is_err());
        assert!(read(&definition, None, &["max_kwh=-1".into()]).is_err());
    }

    #[test]
    fn frozen_copy_is_independent_of_the_editable_source() {
        let directory = tempfile::tempdir().unwrap();
        let source: PathBuf = directory.path().join("source");
        let target = directory.path().join("target");
        fs::write(&source, b"before").unwrap();
        let (size, checksum) = copy_file(&source, &target, 64).unwrap();
        fs::write(&source, b"after").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"before");
        assert_eq!(
            transfers::checksum(&mut File::open(target).unwrap()).unwrap(),
            (size, checksum)
        );
    }
}
