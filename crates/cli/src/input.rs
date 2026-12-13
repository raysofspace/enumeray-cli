use crate::local::{self, Dir, canonical, decode, required_number, same_file};
use crate::{Error, Result, parameters};
use rustix::fs::{self, Mode, Stat};
use serde_json::{Value, json};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const MAX_FILE: u64 = 167_772_160_000;
pub const MAX_PARAMETERS: usize = 1 << 20;

pub struct Plan {
    pub parameters: Value,
    pub sources: Value,
    file: Option<Source>,
    parameter_file: Option<Stat>,
    root: Option<Dir>,
    names: Vec<String>,
}

struct Source {
    name: String,
    file: File,
    stat: Stat,
}

pub fn inspect(
    workspace: &Dir,
    selected: Option<&Path>,
    state_root: &Path,
    description: &Value,
    sets: &[String],
) -> Result<Plan> {
    let contract = &description["inputs"];
    if !local::input_contract(contract) {
        return Err(Error::invalid("Unsupported input declaration"));
    }
    let root = match selected {
        Some(path) => {
            let path = local::resolve(&workspace.path, path);
            check_root(&path, workspace, state_root)?;
            Some(
                Dir::open(&path, false)
                    .map_err(|_| Error::invalid("Expected an existing safe --inputs directory"))?,
            )
        }
        None if workspace.stat("inputs")?.is_some() => {
            check_root(&workspace.path.join("inputs"), workspace, state_root)?;
            Some(
                workspace
                    .child("inputs")
                    .map_err(|_| bad_path("Expected a safe input directory", "inputs"))?,
            )
        }
        None => None,
    };
    let names = match &root {
        Some(root) => root.names()?,
        None => Vec::new(),
    };
    let files = contract["files"].as_object().expect("checked declaration");
    let mut supplied = json!({});
    let mut parameter_file = None;
    let mut file = None;
    for name in &names {
        let directory = root.as_ref().expect("the listing has a root");
        let opened = directory
            .file(name)
            .map_err(|_| bad_path("Expected a safe regular input file", name))?;
        let stat =
            fs::fstat(&opened).map_err(|_| bad_path("Could not inspect input file", name))?;
        if stat.st_dev != directory.identity()?.st_dev {
            return Err(bad_path("Input file crosses a mount boundary", name));
        }
        if name == "parameters.json" {
            let mut bytes = Vec::new();
            (&opened)
                .take(local::JSON_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > local::JSON_LIMIT
                || !directory
                    .stat(name)?
                    .is_some_and(|after| same_file(&stat, &after))
            {
                return Err(bad_path("Parameter file changed or is too large", name));
            }
            supplied = decode(&bytes).map_err(|_| bad_path("Invalid parameter JSON", name))?;
            parameter_file = Some(stat);
        } else if files.contains_key(name) {
            let ceiling = required_number(description, "max_input_bytes")?.min(MAX_FILE);
            let size = u64::try_from(stat.st_size)
                .map_err(|_| bad_path("Invalid input file length", name))?;
            if size > ceiling {
                return Err(Error::new(2, "limit_exceeded", "Input file exceeds the byte limit")
                    .with_details(json!({"input_path": name, "total_bytes": size, "max_input_bytes": ceiling})));
            }
            file = Some(Source {
                name: name.clone(),
                file: opened,
                stat,
            });
        } else {
            return Err(bad_path("Undeclared input file", name));
        }
    }
    if let Some((name, slot)) = files.iter().next()
        && slot["required"] != false
        && file.is_none()
    {
        return Err(bad_path("Required input file is missing", name));
    }
    let (parameters, sources) = parameter_values(&contract["parameters"], supplied, sets)?;
    Ok(Plan {
        parameters,
        sources,
        file,
        parameter_file,
        root,
        names,
    })
}

fn check_root(path: &Path, workspace: &Dir, state_root: &Path) -> Result<()> {
    for control in [
        &workspace.path.join("runs"),
        &workspace.path.join(".enumeray"),
        state_root,
    ] {
        if path.starts_with(control) || control.starts_with(path) {
            return Err(Error::invalid(
                "The input directory overlaps Enumeray state",
            ));
        }
    }
    for ancestor in path.ancestors() {
        let name = ancestor.file_name().and_then(|name| name.to_str());
        if name.is_some_and(|name| local::folded(name) == ".enumeray") {
            return Err(Error::invalid(
                "The input directory overlaps Enumeray state",
            ));
        }
        if name == Some("runs")
            && let Some(parent) = ancestor.parent()
            && let Some(meta) = Dir::open_optional(&parent.join(".enumeray"))?
            && meta.stat("workspace.json")?.is_some()
        {
            return Err(Error::invalid(
                "The input directory overlaps another workspace's runs",
            ));
        }
    }
    Ok(())
}

fn parameter_values(
    schema: &Value,
    mut supplied: Value,
    sets: &[String],
) -> Result<(Value, Value)> {
    let supplied_values = supplied
        .as_object_mut()
        .ok_or_else(|| bad_path("Expected a parameter JSON object", "parameters.json"))?;
    let properties = schema["properties"]
        .as_object()
        .expect("checked declaration");
    let mut sources = serde_json::Map::new();
    for key in supplied_values.keys() {
        if !properties.contains_key(key) {
            return Err(bad_parameter("Undeclared input parameter", key));
        }
        sources.insert(key.clone(), json!("file"));
    }
    for assignment in sets {
        let (key, argument) = assignment
            .split_once('=')
            .ok_or_else(|| Error::invalid("Expected --set KEY=JSON"))?;
        if !properties.contains_key(key) {
            return Err(bad_parameter("Undeclared input parameter", key));
        }
        let value = decode(argument.as_bytes())
            .ok()
            .filter(|value| matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_)))
            .ok_or_else(|| bad_parameter("Expected a JSON scalar for --set", key))?;
        supplied_values.insert(key.to_owned(), value);
        sources.insert(key.to_owned(), json!("set"));
    }
    let effective = parameters::effective(schema, &supplied)
        .map_err(|key| bad_parameter("Invalid or missing effective parameter", &key))?;
    if canonical(&effective)?.len() > MAX_PARAMETERS {
        return Err(Error::new(
            2,
            "limit_exceeded",
            "Effective parameters exceed the byte limit",
        ));
    }
    for key in effective
        .as_object()
        .expect("effective parameters are an object")
        .keys()
    {
        sources
            .entry(key.clone())
            .or_insert_with(|| json!("default"));
    }
    Ok((effective, Value::Object(sources)))
}

fn bad_parameter(message: &'static str, parameter: &str) -> Error {
    Error::invalid(message).with_details(json!({"parameter": parameter}))
}

pub fn bad_path(message: &'static str, path: &str) -> Error {
    Error::invalid(message).with_details(json!({"input_path": path}))
}

impl Plan {
    pub fn freeze(self, target: &Dir) -> Result<Value> {
        target.write_new("parameters.json", &canonical(&self.parameters)?, Mode::RUSR)?;
        let mut inventory = Vec::new();
        if let Some(mut item) = self.file {
            let directory = self.root.as_ref().expect("the file has a source directory");
            let mut frozen = target.create_file(&item.name, Mode::RUSR)?;
            let expected_size = item.stat.st_size as u64;
            let (size, digest) = crate::submission::copy_hashed(
                (&mut item.file).take(expected_size + 1),
                &mut frozen,
            )?;
            let after =
                fs::fstat(&item.file).map_err(|_| Error::local("Could not verify frozen input"))?;
            if !same_file(&item.stat, &after)
                || size != expected_size
                || !directory
                    .stat(&item.name)?
                    .is_some_and(|actual| same_file(&item.stat, &actual))
            {
                return Err(bad_path("Input changed while freezing", &item.name));
            }
            frozen.sync_all()?;
            target.sync()?;
            inventory
                .push(json!({"kind": "file", "path": item.name, "size": size, "sha256": digest}));
        }
        if let Some(root) = self.root {
            let parameters = root.stat("parameters.json")?;
            let unchanged = match (&self.parameter_file, &parameters) {
                (Some(before), Some(after)) => same_file(before, after),
                (None, None) => true,
                _ => false,
            };
            if !unchanged {
                return Err(bad_path(
                    "Parameter file changed while freezing",
                    "parameters.json",
                ));
            }
            let current = Dir::open(&root.path, false)?.identity()?;
            let captured = root.identity()?;
            if (current.st_dev, current.st_ino) != (captured.st_dev, captured.st_ino)
                || root.names()? != self.names
            {
                return Err(bad_path("Input directory changed while freezing", "inputs"));
            }
        }
        Ok(json!(inventory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freezing_rejects_replaced_parameter_identity_with_the_same_inventory() {
        let path = std::env::temp_dir().canonicalize().unwrap();
        let base = Dir::open(&path, false).unwrap();
        let workspace = base.mkdir(&local::unique()).unwrap();
        let inputs = workspace.mkdir("inputs").unwrap();
        let frozen = workspace.mkdir("frozen").unwrap();
        inputs
            .write_new("parameters.json", b"{\"threshold\":120}", Mode::RUSR)
            .unwrap();
        inputs
            .write_new("readings.csv", b"fixture", Mode::RUSR)
            .unwrap();
        let description = json!({"max_input_bytes": 100, "inputs": {
            "files": {"readings.csv": {"kind": "file"}},
            "parameters": {"type": "object", "additionalProperties": false,
                           "properties": {"threshold": {"type": "integer"}}},
        }});
        let state = workspace.path.join("state");
        let plan = inspect(&workspace, None, &state, &description, &[]).unwrap();

        // Replace the object after safe inspection but preserve the exact names.
        workspace
            .write_new("replacement", b"{\"threshold\":130}", Mode::RUSR)
            .unwrap();
        workspace
            .rename("replacement", &inputs, "parameters.json")
            .unwrap();
        let error = plan.freeze(&frozen).unwrap_err();
        assert_eq!(error.code, "invalid_input");
        assert_eq!(error.details["input_path"], "parameters.json");
        std::fs::remove_dir_all(&workspace.path).unwrap();
    }
}
