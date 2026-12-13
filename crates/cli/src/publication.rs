use crate::local::{self, Dir, canonical, decode, hash, portable, required_string, same_file};
use crate::submission::copy_hashed;
use crate::{Error, Result};
use rustix::fs::{FileType, Mode, Stat};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Release {
    pub dir: Dir,
    pub digest: String,
    pub manifest: Value,
    pub entrypoint: String,
    pub runtime: Runtime,
}

impl Release {
    pub fn open(releases: &Dir, digest: &str) -> Result<Self> {
        if digest.len() != 64 || !local::lower_hex(digest) {
            return Err(Error::local(
                "The saved staged release has an invalid digest",
            ));
        }
        let dir = releases.child(digest)?;
        let prepared = load_release(&dir, None)?;
        if prepared.digest != digest {
            return Err(Error::local(
                "The staged release no longer matches its saved digest",
            ));
        }
        Ok(Self {
            dir,
            digest: prepared.digest,
            manifest: prepared.manifest,
            entrypoint: prepared.entrypoint,
            runtime: prepared.runtime,
        })
    }

    pub fn candidate(&self) -> Value {
        json!({"digest": self.digest, "smoke_test": self.manifest.get("smoke_test").is_some(),
            "description": self.manifest["description"].as_str().unwrap_or(""),
            "inputs": self.manifest["inputs"], "outputs": self.manifest["outputs"],
            "can_cancel": true, "execution_budget_seconds": null})
    }

    pub fn name(&self) -> Result<&str> {
        required_string(&self.manifest, "name")
    }

    pub fn revalidate(&self) -> Result<()> {
        let current = load_release(&self.dir, None)?;
        if current.digest != self.digest || current.runtime != self.runtime {
            return Err(Error::local(
                "The staged release no longer matches its pinned digest",
            ));
        }
        Ok(())
    }
}

pub fn stage(project: &Dir, releases: &Dir) -> Result<Release> {
    let name = format!(".stage-{}", local::unique());
    let staging = releases.mkdir(&name)?;
    let result = (|| {
        let prepared = load_release(project, Some(&staging))?;
        let installed = if releases.stat(&prepared.digest)?.is_some() {
            let existing = releases.child(&prepared.digest)?;
            let saved = load_release(&existing, None)?;
            if saved.digest != prepared.digest || saved.runtime != prepared.runtime {
                return Err(Error::local("An existing release failed verification"));
            }
            existing
        } else {
            releases.rename(&name, releases, &prepared.digest)?;
            releases.child(&prepared.digest)?
        };
        Ok(Release {
            dir: installed,
            digest: prepared.digest,
            manifest: prepared.manifest,
            entrypoint: prepared.entrypoint,
            runtime: prepared.runtime,
        })
    })();
    if releases.stat(&name)?.is_some() {
        std::fs::remove_dir_all(staging.path)?;
        releases.sync()?;
    }
    result
}

struct Prepared {
    digest: String,
    manifest: Value,
    entrypoint: String,
    runtime: Runtime,
}

fn load_release(root: &Dir, target: Option<&Dir>) -> Result<Prepared> {
    let before = root
        .stat("publication.json")?
        .ok_or_else(|| Error::invalid("Missing publication.json"))?;
    let original = root.read("publication.json", local::JSON_LIMIT)?;
    let manifest = decode(&original)?;
    let (source, entrypoint) = validate(&manifest)?;
    let runtime = Runtime::load(root, target, &manifest)?;
    let mut walk = Inventory {
        root_identity: root.identity()?,
        entries: BTreeMap::new(),
        keys: BTreeSet::new(),
    };
    for path in &source {
        walk.select(root, target, "", path)?;
    }
    if let Some(fixture) = manifest["smoke_test"].as_str() {
        walk.select(root, target, "", fixture)?;
        smoke_fixture(target.unwrap_or(root), &manifest)?;
    }
    let after = root
        .stat("publication.json")?
        .ok_or_else(|| Error::local("The publication changed during staging"))?;
    if !same_file(&before, &after) || root.read("publication.json", local::JSON_LIMIT)? != original
    {
        return Err(Error::local("The publication changed during staging"));
    }
    if !walk.entries.get(&entrypoint).is_some_and(|entry| {
        entry["kind"] == "file" && (runtime != Runtime::Executable || entry["executable"] == true)
    }) {
        return Err(Error::invalid(
            "The entrypoint must be a staged regular file, executable without a declared runtime",
        ));
    }
    if let Some(target) = target {
        target.write_new("publication.json", &original, Mode::RUSR)?;
    }
    let entries: Vec<_> = walk.entries.into_values().collect();
    let digest = hash(&canonical(
        &json!({"manifest": manifest, "entries": entries, "runtime": runtime.identity()}),
    )?);
    Ok(Prepared {
        digest,
        manifest,
        entrypoint,
        runtime,
    })
}

pub fn label(value: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > 120 {
        return Err(Error::invalid(
            "Expected a nonblank publication label of 1–120 characters",
        ));
    }
    Ok(())
}

fn validate(manifest: &Value) -> Result<(Vec<String>, String)> {
    let keys = [
        "schema_version",
        "name",
        "description",
        "source",
        "entrypoint",
        "inputs",
        "outputs",
        "runtime",
        "smoke_test",
        "smoke_test_timeout_seconds",
    ];
    if manifest["schema_version"] != 1
        || !manifest
            .as_object()
            .is_some_and(|object| object.keys().all(|key| keys.contains(&key.as_str())))
        || !local::input_contract(&manifest["inputs"])
    {
        return Err(Error::invalid(
            "Unsupported publication fields or input declarations",
        ));
    }
    label(required_string(manifest, "name")?)?;
    if manifest.get("description").is_some_and(|value| {
        !value
            .as_str()
            .is_some_and(|text| text.chars().count() <= 4096)
    }) {
        return Err(Error::invalid("Invalid publication description"));
    }
    let output = manifest["outputs"]
        .as_object()
        .ok_or_else(|| Error::invalid("Missing publication output declarations"))?;
    let mut names = BTreeSet::new();
    for (name, slot) in output {
        portable(name)?;
        if name.contains('/')
            || !names.insert(local::folded(name))
            || !slot.as_object().is_some_and(|item| {
                item.keys()
                    .all(|key| matches!(key.as_str(), "kind" | "required" | "label" | "media_type"))
            })
            || slot.get("kind").is_some_and(|kind| kind != "file")
            || slot
                .get("required")
                .is_some_and(|required| !required.is_boolean())
        {
            return Err(Error::invalid("Unsafe or unsupported output declaration"));
        }
        if let Some(output_label) = slot.get("label") {
            label(
                output_label
                    .as_str()
                    .ok_or_else(|| Error::invalid("Invalid output label"))?,
            )?;
        }
        if let Some(media) = slot.get("media_type") {
            let valid = media
                .as_str()
                .and_then(|value| value.split_once('/'))
                .is_some_and(|(first, second)| {
                    [first, second].iter().all(|part| {
                        !part.is_empty()
                            && part.bytes().all(|c| {
                                c.is_ascii_lowercase()
                                    || c.is_ascii_digit()
                                    || b"!#$&^_.+-".contains(&c)
                            })
                    })
                });
            if !valid {
                return Err(Error::invalid("Invalid output media type"));
            }
        }
    }
    let source = manifest["source"]
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| Error::invalid("The publication needs at least one source path"))?;
    let mut roots = BTreeSet::new();
    for node in source {
        let path = node
            .as_str()
            .ok_or_else(|| Error::invalid("Invalid source path"))?;
        portable(path)?;
        if local::folded(path.split('/').next().unwrap_or_default()) == "publication.json"
            || roots.iter().any(|existing: &String| {
                existing == path || below(existing, path) || below(path, existing)
            })
        {
            return Err(Error::invalid("Overlapping publication source paths"));
        }
        roots.insert(path.to_owned());
    }
    if let Some(fixture) = manifest.get("smoke_test") {
        let path = fixture
            .as_str()
            .ok_or_else(|| Error::invalid("Invalid smoke fixture path"))?;
        portable(path)?;
        if local::folded(path.split('/').next().unwrap_or_default()) == "publication.json"
            || roots.iter().any(|existing| {
                let left = local::folded(existing);
                let right = local::folded(path);
                left == right || below(&left, &right) || below(&right, &left)
            })
        {
            return Err(Error::invalid(
                "The smoke fixture overlaps publication source",
            ));
        }
    }
    if let Some(timeout) = manifest.get("smoke_test_timeout_seconds")
        && (manifest.get("smoke_test").is_none() || smoke_seconds(timeout).is_none())
    {
        return Err(Error::invalid(
            "Invalid smoke_test_timeout_seconds for this publication",
        ));
    }
    let entry = required_string(manifest, "entrypoint")?;
    portable(entry)?;
    Ok((roots.into_iter().collect(), entry.to_owned()))
}

fn below(child: &str, parent: &str) -> bool {
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

struct Inventory {
    root_identity: Stat,
    entries: BTreeMap<String, Value>,
    keys: BTreeSet<String>,
}

impl Inventory {
    fn select(&mut self, root: &Dir, target: Option<&Dir>, prefix: &str, path: &str) -> Result<()> {
        let (name, rest) = path
            .split_once('/')
            .map_or((path, None), |(name, rest)| (name, Some(rest)));
        let full = format!("{prefix}{name}");
        let stat = root
            .stat(name)?
            .ok_or_else(|| Error::invalid("Declared source path does not exist"))?;
        if stat.st_dev != self.root_identity.st_dev {
            return Err(Error::invalid("A source path crosses a mount"));
        }
        match (FileType::from_raw_mode(stat.st_mode), rest) {
            (FileType::Directory, rest) => {
                if !self.entries.contains_key(&full) {
                    self.add(&full, json!({"path": full, "kind": "directory"}))?;
                }
                let selected = root.child(name)?;
                if !same_file(&stat, &selected.identity()?) {
                    return Err(Error::local("A source directory changed while staging"));
                }
                let copy = target.map(|dir| dir.ensure(name)).transpose()?;
                let nested = format!("{full}/");
                if let Some(rest) = rest {
                    self.select(&selected, copy.as_ref(), &nested, rest)?;
                } else {
                    let children = selected.names()?;
                    for child in &children {
                        self.select(&selected, copy.as_ref(), &nested, child)?;
                    }
                    if selected.names()? != children {
                        return Err(Error::local("A source directory changed while staging"));
                    }
                }
                let end = root
                    .stat(name)?
                    .ok_or_else(|| Error::local("A source directory disappeared"))?;
                if !same_file(&stat, &end) {
                    return Err(Error::local("A source directory changed while staging"));
                }
            }
            (FileType::RegularFile, None) => self.copy_file(root, target, name, &full, &stat)?,
            _ => {
                return Err(Error::invalid(
                    "Source paths must be regular files or directories",
                ));
            }
        }
        Ok(())
    }

    fn copy_file(
        &mut self,
        root: &Dir,
        target: Option<&Dir>,
        name: &str,
        path: &str,
        before: &Stat,
    ) -> Result<()> {
        portable(path)?;
        let source = root.file(name)?;
        let opened = rustix::fs::fstat(&source)
            .map_err(|_| Error::local("Could not check the opened source file"))?;
        if !same_file(before, &opened) {
            return Err(Error::local("A source file changed while staging"));
        }
        let executable = before.st_mode & 0o111 != 0;
        let mode = if executable {
            Mode::RUSR | Mode::XUSR
        } else {
            Mode::RUSR
        };
        let accepted_size = u64::try_from(before.st_size)
            .map_err(|_| Error::invalid("Invalid source file size"))?;
        let mut reader = (&source).take(accepted_size.saturating_add(1));
        let (size, sha256) = if let Some(target) = target {
            let mut file = target.create_file(name, mode)?;
            let evidence = copy_hashed(&mut reader, &mut file)?;
            file.sync_all()?;
            target.sync()?;
            if copy_hashed(target.file(name)?, io::sink())? != evidence {
                return Err(Error::local("Staged bytes failed verification"));
            }
            evidence
        } else {
            copy_hashed(&mut reader, io::sink())?
        };
        let end = root
            .stat(name)?
            .ok_or_else(|| Error::local("A source file disappeared"))?;
        if size != accepted_size || !same_file(before, &end) {
            return Err(Error::local("A source file changed while staging"));
        }
        self.add(path, json!({"path": path, "kind": "file", "size": size, "sha256": sha256, "executable": executable}))
    }

    fn add(&mut self, path: &str, value: Value) -> Result<()> {
        portable(path)?;
        if !self.keys.insert(local::folded(path))
            || self.entries.insert(path.to_owned(), value).is_some()
        {
            return Err(Error::invalid("Conflicting publication source paths"));
        }
        Ok(())
    }
}

#[derive(PartialEq)]
pub enum Runtime {
    Executable,
    Python { path: PathBuf, identity: Value },
}

impl Runtime {
    fn load(root: &Dir, target: Option<&Dir>, manifest: &Value) -> Result<Self> {
        let Some(declaration) = manifest.get("runtime") else {
            return Ok(Self::Executable);
        };
        let requested = declaration["python"]
            .as_str()
            .filter(|value| {
                value.strip_prefix("3.").is_some_and(|minor| {
                    (1..=2).contains(&minor.len())
                        && !minor.starts_with('0')
                        && minor.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            .filter(|_| {
                declaration
                    .as_object()
                    .is_some_and(|object| object.len() == 1)
            })
            .ok_or_else(|| {
                Error::invalid("Expected a Python 3 major and minor in runtime.python")
            })?;
        let name = format!("python{requested}");
        let runtime = if let Some(target) = target {
            let path = python_path(&name)?;
            let sha256 = python_digest(&path)?;
            let private = target.mkdir(".enumeray")?;
            let version = python_version(&path, requested, &private)?;
            if python_digest(&path)? != sha256 {
                return Err(Error::local(
                    "The Python interpreter changed during verification",
                ));
            }
            let identity =
                json!({"kind": "python", "name": name, "version": version, "sha256": sha256});
            let absolute = path
                .to_str()
                .ok_or_else(|| Error::invalid("The Python path is not UTF-8"))?;
            private.write_json(
                "runtime.json",
                &json!({"path": absolute, "identity": identity}),
            )?;
            Self::Python { path, identity }
        } else {
            let saved = root.child(".enumeray")?.json("runtime.json")?;
            let path = PathBuf::from(required_string(&saved, "path")?);
            let identity = saved["identity"].clone();
            let portable = &identity;
            if portable["kind"] != "python"
                || portable["name"] != name
                || !portable["version"]
                    .as_str()
                    .is_some_and(|version| version.starts_with(&format!("{requested}.")))
                || !portable.as_object().is_some_and(|object| object.len() == 4)
            {
                return Err(Error::local("The saved Python identity is invalid"));
            }
            Self::Python { path, identity }
        };
        runtime.verify()?;
        Ok(runtime)
    }

    fn identity(&self) -> Value {
        match self {
            Self::Executable => json!({"kind": "executable"}),
            Self::Python { identity, .. } => identity.clone(),
        }
    }

    fn verify(&self) -> Result<()> {
        if let Self::Python { path, identity } = self
            && python_digest(path)? != identity["sha256"]
        {
            return Err(Error::local(
                "The pinned Python interpreter changed. Restore the recorded runtime.",
            ));
        }
        Ok(())
    }

    pub fn command(&self, script: &Path) -> Result<Command> {
        self.verify()?;
        Ok(match self {
            Self::Executable => Command::new(script),
            Self::Python { path, .. } => {
                let mut command = Command::new(path);
                command.arg("-B").arg(script);
                command
            }
        })
    }
}

fn python_path(name: &str) -> Result<PathBuf> {
    let candidate = match std::env::var_os("ENUMERAY_SHARE_PYTHON") {
        Some(absolute) => {
            let absolute = PathBuf::from(absolute);
            if !absolute.is_absolute() {
                return Err(Error::invalid(
                    "ENUMERAY_SHARE_PYTHON must be an absolute path",
                ));
            }
            absolute
        }
        None => {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(name))
                .find(|path| {
                    path.metadata()
                        .is_ok_and(|stat| stat.is_file() && stat.mode() & 0o111 != 0)
                })
                .ok_or_else(|| {
                    Error::invalid(
                        "The requested Python interpreter was not found on the host PATH",
                    )
                })?
        }
    };
    candidate
        .canonicalize()
        .map_err(|_| Error::invalid("The requested Python interpreter does not exist"))
}

fn python_digest(path: &Path) -> Result<String> {
    use rustix::fs::{FileType, OFlags};
    if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(Error::local(
            "The pinned Python interpreter path is unavailable or changed",
        ));
    }
    let source = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(std::fs::File::from)
    .map_err(|_| Error::local("Could not open the pinned Python interpreter"))?;
    let before = rustix::fs::fstat(&source)
        .map_err(|_| Error::local("Could not inspect the pinned Python interpreter"))?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_mode & 0o111 == 0
    {
        return Err(Error::invalid(
            "The requested Python interpreter is not an executable file",
        ));
    }
    let accepted = u64::try_from(before.st_size)
        .map_err(|_| Error::invalid("Invalid Python interpreter size"))?;
    let (size, sha256) = copy_hashed(source.take(accepted.saturating_add(1)), io::sink())?;
    let after = rustix::fs::lstat(path).map_err(|_| {
        Error::local("The pinned Python interpreter disappeared during verification")
    })?;
    if size != accepted || !same_file(&before, &after) {
        return Err(Error::local(
            "The pinned Python interpreter changed during verification",
        ));
    }
    Ok(sha256)
}

fn python_version(path: &Path, requested: &str, private: &Dir) -> Result<String> {
    const PROBE: &str = "import json,sys; print(json.dumps(list(sys.version_info)))";
    let mut capture = private.private_scratch()?;
    let mut child = Command::new(path)
        .args(["-I", "-B", "-c", PROBE])
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(capture.try_clone()?)
        .spawn()
        .map_err(|_| Error::invalid("Could not run the requested Python interpreter"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            return Err(Error::invalid(
                "The requested Python interpreter did not identify itself",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let invalid = || {
        Error::invalid("The requested Python interpreter reported a different or invalid version")
    };
    if !status.success() {
        return Err(invalid());
    }
    capture.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    capture.take(129).read_to_end(&mut bytes)?;
    if bytes.len() > 128 {
        return Err(invalid());
    }
    let report = decode(&bytes).map_err(|_| invalid())?;
    let values = report
        .as_array()
        .filter(|values| values.len() == 5)
        .ok_or_else(invalid)?;
    let major = values[0].as_u64().ok_or_else(invalid)?;
    let minor = values[1].as_u64().ok_or_else(invalid)?;
    let micro = values[2].as_u64().ok_or_else(invalid)?;
    let serial = values[4].as_u64().ok_or_else(invalid)?;
    if format!("{major}.{minor}") != requested {
        return Err(invalid());
    }
    let suffix = match values[3].as_str() {
        Some("alpha") => format!("a{serial}"),
        Some("beta") => format!("b{serial}"),
        Some("candidate") => format!("rc{serial}"),
        Some("final") if serial == 0 => String::new(),
        _ => return Err(invalid()),
    };
    Ok(format!("{major}.{minor}.{micro}{suffix}"))
}

fn smoke_seconds(value: &Value) -> Option<u64> {
    let seconds = value.as_f64()?;
    (seconds.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&seconds))
        .then_some(seconds as u64)
}

pub struct SmokeFixture {
    pub inputs: Dir,
    pub expected: Dir,
    pub parameters: Value,
    pub budget: Duration,
}

pub fn smoke_fixture(root: &Dir, manifest: &Value) -> Result<Option<SmokeFixture>> {
    let Some(path) = manifest["smoke_test"].as_str() else {
        return Ok(None);
    };
    let mut fixture = root.child(path.split('/').next().unwrap_or_default())?;
    for part in path.split('/').skip(1) {
        fixture = fixture.child(part)?;
    }
    if fixture.names()? != ["expected", "inputs"] {
        return Err(Error::invalid(
            "The smoke fixture must contain exactly inputs and expected directories",
        ));
    }
    let inputs = fixture.child("inputs")?;
    let expected = fixture.child("expected")?;
    file_tree(&inputs, &manifest["inputs"]["files"], true)?;
    file_tree(&expected, &manifest["outputs"], false)?;
    let raw = if inputs.stat("parameters.json")?.is_some() {
        inputs.json("parameters.json")?
    } else {
        json!({})
    };
    let parameters = crate::parameters::effective(&manifest["inputs"]["parameters"], &raw)
        .map_err(|_| Error::invalid("The smoke fixture parameters are invalid"))?;
    let seconds = smoke_seconds(&manifest["smoke_test_timeout_seconds"]).unwrap_or(120);
    Ok(Some(SmokeFixture {
        inputs,
        expected,
        parameters,
        budget: Duration::from_secs(seconds),
    }))
}

pub fn file_tree(root: &Dir, slots: &Value, parameters: bool) -> Result<Vec<String>> {
    let names = root.names()?;
    let root_device = root.identity()?.st_dev;
    let slots = slots
        .as_object()
        .ok_or_else(|| Error::invalid("Expected declared file slots"))?;
    let declared = names
        .iter()
        .all(|name| slots.contains_key(name) || parameters && name == "parameters.json");
    let required = slots
        .iter()
        .all(|(name, slot)| slot["required"] == false || names.contains(name));
    if !declared || !required {
        return Err(Error::invalid(
            "A fixture has an undeclared file or is missing a required file",
        ));
    }
    for name in &names {
        let stat = root
            .stat(name)?
            .ok_or_else(|| Error::invalid("A fixture file is missing"))?;
        if !local::regular(&stat) || stat.st_dev != root_device {
            return Err(Error::invalid(
                "Fixture entries must be regular files on the same filesystem",
            ));
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_probe_and_runtime_pin_reject_replacement_and_allow_restoration() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let root = Dir::open(&root, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let path = root.path.join("python3.12");
        let executable = Mode::RUSR | Mode::XUSR;
        let original =
            b"#!/bin/sh\n[ \"$1\" = -I ] && [ \"$3\" = -c ] && printf '[3,12,8,\"final\",0]\\n'\n";
        assert!(python_digest(&path).is_err());
        root.write_new("python3.12", original, executable).unwrap();
        assert_eq!(python_version(&path, "3.12", &root).unwrap(), "3.12.8");
        assert!(python_version(&path, "3.11", &root).is_err());
        let identity = json!({"kind": "python", "version": "3.12.8", "name": "python3.12", "sha256": python_digest(&path).unwrap()});
        let runtime = Runtime::Python { path, identity };
        assert!(runtime.command(Path::new("/staged/run.py")).is_ok());
        root.remove_file("python3.12").unwrap();
        root.write_new("python3.12", b"#!/bin/sh\nexit 0\n", executable)
            .unwrap();
        assert!(runtime.command(Path::new("/staged/run.py")).is_err());
        root.remove_file("python3.12").unwrap();
        root.write_new("python3.12", original, executable).unwrap();
        assert!(runtime.command(Path::new("/staged/run.py")).is_ok());
        std::fs::remove_dir_all(&root.path).unwrap();
    }
}
