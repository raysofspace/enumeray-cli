use crate::data_tree::{self, SnapshotPlan};
use crate::local::{self, Dir, canonical, decode, hash, portable, required_string, same_file};
use crate::submission::copy_hashed;
use crate::{Error, Result};
use rustix::fs::{FileType, Mode, Stat};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Release {
    pub dir: Dir,
    pub digest: String,
    pub manifest: Value,
    pub entrypoint: String,
    pub entrypoint_fingerprint: (u64, String),
    pub runtime: Runtime,
}

impl Release {
    pub fn open(releases: &Dir, digest: &str) -> Result<Self> {
        if digest.len() != 64 || !local::lower_hex(digest) {
            return Err(Error::local(
                "The saved staged release has an invalid digest",
            ));
        }
        let dir = data_tree::directory_at(releases, digest)?;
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
            entrypoint_fingerprint: prepared.entrypoint_fingerprint,
            runtime: prepared.runtime,
        })
    }

    pub fn candidate(&self) -> Value {
        json!({"digest": self.digest, "smoke_test": self.manifest.get("smoke_test").is_some(),
            "description": self.manifest["description"].as_str().unwrap_or(""),
            "inputs": self.manifest["inputs"], "outputs": self.manifest["outputs"],
            "can_cancel": true, "execution_budget_seconds": self.manifest["execution_budget_seconds"]})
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
    let staging = releases.mkdir_data_directory(&name)?;
    let result = (|| {
        let prepared = load_release(project, Some(&staging))?;
        let installed =
            match releases.install_owned_directory(&name, &staging, releases, &prepared.digest)? {
                Some(installed) => installed,
                None => {
                    let existing = data_tree::directory_at(releases, &prepared.digest)?;
                    let saved = load_release(&existing, None)?;
                    if saved.digest != prepared.digest || saved.runtime != prepared.runtime {
                        return Err(Error::local("An existing release failed verification"));
                    }
                    releases.open_owned_directory(&prepared.digest, &existing)?
                }
            };
        Ok(Release {
            dir: installed,
            digest: prepared.digest,
            manifest: prepared.manifest,
            entrypoint: prepared.entrypoint,
            entrypoint_fingerprint: prepared.entrypoint_fingerprint,
            runtime: prepared.runtime,
        })
    })();
    releases.discard_staged_directory(&name, &staging)?;
    result
}

struct Prepared {
    digest: String,
    manifest: Value,
    entrypoint: String,
    entrypoint_fingerprint: (u64, String),
    runtime: Runtime,
}

fn load_release(root: &Dir, target: Option<&Dir>) -> Result<Prepared> {
    let before = root
        .stat("publication.json")?
        .ok_or_else(|| Error::invalid("Missing publication.json"))?;
    let original = root.read_data("publication.json", local::JSON_LIMIT)?;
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
    if !same_file(&before, &after)
        || root.read_data("publication.json", local::JSON_LIMIT)? != original
    {
        return Err(Error::local("The publication changed during staging"));
    }
    let entry = walk.entries.get(&entrypoint)
        .filter(|entry| entry["kind"] == "file"
            && (runtime != Runtime::Executable || entry["executable"] == true))
        .ok_or_else(|| Error::invalid(
            "The entrypoint must be a staged regular file, executable without a declared runtime",
        ))?;
    let entrypoint_fingerprint = (
        local::required_number(entry, "size")?,
        required_string(entry, "sha256")?.to_owned(),
    );
    if let Some(target) = target {
        target.write_new("publication.json", &original, Mode::RUSR)?;
    }
    walk.verify_staged_membership(target.unwrap_or(root), &runtime)?;
    let entries: Vec<_> = walk.entries.into_values().collect();
    let digest = hash(&canonical(
        &json!({"manifest": manifest, "entries": entries, "runtime": runtime.identity()}),
    )?);
    Ok(Prepared {
        digest,
        manifest,
        entrypoint,
        entrypoint_fingerprint,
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
        "execution_budget_seconds",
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
    if manifest
        .get("execution_budget_seconds")
        .is_some_and(|value| {
            !value
                .as_u64()
                .is_some_and(|seconds| (1..=u64::from(u32::MAX)).contains(&seconds))
        })
    {
        return Err(Error::invalid("Invalid local execution budget"));
    }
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
            || slot
                .get("kind")
                .is_some_and(|kind| kind != "file" && kind != "directory")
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
            if slot["kind"] == "directory" {
                return Err(Error::invalid("Only file outputs have a media type"));
            }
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
    fn verify_staged_membership(&self, root: &Dir, runtime: &Runtime) -> Result<()> {
        let mut children = BTreeMap::<&str, BTreeSet<&str>>::new();
        let top = children.entry("").or_default();
        top.insert("publication.json");
        if matches!(runtime, Runtime::Python { .. }) {
            top.insert(".enumeray");
            children
                .entry(".enumeray")
                .or_default()
                .insert("runtime.json");
        }
        for (path, entry) in &self.entries {
            let (parent, name) = data_tree::split(path);
            children.entry(parent).or_default().insert(name);
            if entry["kind"] == "directory" {
                children.entry(path).or_default();
            }
        }
        for (path, expected) in children {
            let names = data_tree::directory_at(root, path)?.names()?;
            if names.len() != expected.len()
                || names.iter().any(|name| !expected.contains(name.as_str()))
            {
                let directory = if path.is_empty() { "." } else { path };
                return Err(
                    Error::local("The staged release directory has unexpected entries")
                        .with_details(json!({"path": directory})),
                );
            }
        }
        Ok(())
    }

    fn select(&mut self, root: &Dir, target: Option<&Dir>, prefix: &str, path: &str) -> Result<()> {
        let (name, rest) = path
            .split_once('/')
            .map_or((path, None), |(name, rest)| (name, Some(rest)));
        let full = format!("{prefix}{name}");
        portable(&full)?;
        let stat = root
            .stat(name)?
            .ok_or_else(|| Error::invalid("Declared source path does not exist"))?;
        if stat.st_dev != self.root_identity.st_dev || !root.same_mount_at(name, &stat)? {
            return Err(Error::invalid("A source path crosses a mount"));
        }
        match (FileType::from_raw_mode(stat.st_mode), rest) {
            (FileType::Directory, rest) => {
                if !self.entries.contains_key(&full) {
                    self.add(&full, json!({"path": full, "kind": "directory"}))?;
                }
                let selected = root.child(name)?;
                if !same_file(&stat, &selected.identity()?) || !root.same_mount_as(&selected)? {
                    return Err(Error::local("A source directory changed while staging"));
                }
                let copy = target
                    .map(|dir| dir.ensure_data_directory(name))
                    .transpose()?;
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
        let source = root.data_file(name)?;
        let opened = rustix::fs::fstat(&source)
            .map_err(|_| Error::local("Could not check the opened source file"))?;
        if !same_file(before, &opened) {
            return Err(Error::local("A source file changed while staging"));
        }
        let executable = before.st_mode & 0o111 != 0;
        if target.is_none()
            && (before.st_mode & 0o7000 != 0 || (executable && before.st_mode & 0o100 == 0))
        {
            return Err(
                Error::local("A staged source file has invalid execution permissions")
                    .with_details(json!({"path": path})),
            );
        }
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
            if copy_hashed(target.data_file(name)?, io::sink())? != evidence {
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
            let private = target.mkdir_data_directory(".enumeray")?;
            let image = PythonImage::open(&path, &private)?;
            let version = python_version(&image, &path, requested, &private)?;
            let identity =
                json!({"kind": "python", "name": name, "version": version, "sha256": image.sha256});
            let absolute = path
                .to_str()
                .ok_or_else(|| Error::invalid("The Python path is not UTF-8"))?;
            private.write_json(
                "runtime.json",
                &json!({"path": absolute, "identity": identity}),
            )?;
            Self::Python { path, identity }
        } else {
            let private = data_tree::directory_at(root, ".enumeray")?;
            let saved = decode(&private.read_data("runtime.json", local::JSON_LIMIT)?)?;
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
            && read_python(path, io::sink())?.1 != identity["sha256"]
        {
            return Err(runtime_changed());
        }
        Ok(())
    }

    pub fn command(&self, script: &Path, private: &Dir) -> Result<Program> {
        match self {
            Self::Executable => Ok(Program {
                command: Command::new(script),
                _image: None,
            }),
            Self::Python { path, identity } => {
                let image = PythonImage::open(path, private)?;
                if image.sha256 != identity["sha256"] {
                    return Err(runtime_changed());
                }
                let mut command = image.command(path);
                command.arg("-B").arg(script);
                Ok(Program {
                    command,
                    _image: Some(image),
                })
            }
        }
    }
}

pub struct Program {
    pub command: Command,
    _image: Option<PythonImage>,
}

fn runtime_changed() -> Error {
    Error::local("The pinned Python interpreter changed. Restore the recorded runtime.")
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

fn read_python(path: &Path, target: impl Write) -> Result<(u64, String)> {
    use rustix::fs::{FileType, OFlags};
    if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(Error::local(
            "The pinned Python interpreter path is unavailable or changed",
        ));
    }
    let mut source = rustix::fs::open(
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
    let (size, sha256) = copy_hashed((&mut source).take(accepted.saturating_add(1)), target)?;
    let handle = rustix::fs::fstat(&source).map_err(|_| runtime_changed())?;
    let current = rustix::fs::lstat(path).map_err(|_| runtime_changed())?;
    if size != accepted || !same_file(&before, &handle) || !same_file(&before, &current) {
        return Err(runtime_changed());
    }
    Ok((size, sha256))
}

struct PythonImage {
    executable: PathBuf,
    sha256: String,
    #[cfg(target_os = "linux")]
    _sealed: File,
    #[cfg(not(target_os = "linux"))]
    snapshot: Dir,
}

impl PythonImage {
    #[cfg(target_os = "linux")]
    fn open(path: &Path, _private: &Dir) -> Result<Self> {
        use rustix::fs::{MemfdFlags, SealFlags, fchmod, fcntl_add_seals, memfd_create};
        use std::os::fd::AsRawFd;

        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let descriptor = match memfd_create("enumeray-python", flags | MemfdFlags::EXEC) {
            Err(rustix::io::Errno::INVAL) => memfd_create("enumeray-python", flags),
            result => result,
        }
        .map_err(|_| Error::local("Could not allocate a private executable image for Python"))?;
        let mut image = File::from(descriptor);
        let fingerprint = read_python(path, &mut image)?;
        fchmod(&image, Mode::RUSR | Mode::XUSR)
            .map_err(|_| Error::local("Could not protect the verified Python image"))?;
        fcntl_add_seals(
            &image,
            SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL,
        )
        .map_err(|_| Error::local("Could not seal the verified Python image"))?;
        image.seek(SeekFrom::Start(0))?;
        let sealed = copy_hashed(
            (&mut image).take(fingerprint.0.saturating_add(1)),
            io::sink(),
        )?;
        if sealed != fingerprint {
            return Err(Error::corruption());
        }

        // Resolve the sealed snapshot through its descriptor before CLOEXEC
        // closes it in the new process. No mutable host path is reopened.
        let executable = PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd()));
        Ok(Self {
            executable,
            sha256: fingerprint.1,
            _sealed: image,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(path: &Path, private: &Dir) -> Result<Self> {
        // macOS does not execute a read descriptor through /dev/fd. Copy
        // the verified handle into this worker's exclusive private state.
        let snapshot = private.mkdir(&format!(".python-{}", local::unique()))?;
        let result = (|| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| Error::invalid("The Python file name is not UTF-8"))?;
            let mut target = snapshot.create_file(name, Mode::RUSR | Mode::XUSR)?;
            let fingerprint = read_python(path, &mut target)?;
            target.sync_all()?;
            snapshot.sync()?;
            if copy_hashed(
                snapshot.file(name)?.take(fingerprint.0.saturating_add(1)),
                io::sink(),
            )? != fingerprint
            {
                return Err(Error::corruption());
            }
            Ok((snapshot.path.join(name), fingerprint.1))
        })();
        match result {
            Ok((executable, sha256)) => Ok(Self {
                executable,
                sha256,
                snapshot,
            }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&snapshot.path);
                Err(error)
            }
        }
    }

    fn command(&self, original: &Path) -> Command {
        let mut command = Command::new(&self.executable);
        // Keep CPython's executable discovery and standard library context.
        command.arg0(original);
        command
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for PythonImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.snapshot.path);
    }
}

fn python_version(
    image: &PythonImage,
    original: &Path,
    requested: &str,
    private: &Dir,
) -> Result<String> {
    const PROBE: &str = "import json,sys; print(json.dumps(list(sys.version_info)))";
    let mut capture = private.private_scratch()?;
    let mut child = image
        .command(original)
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
        return Err(Error::invalid(
            "The verified Python image could not start or load its installed libraries",
        ));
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
    portable(path)?;
    let fixture = data_tree::directory_at(root, path)?;
    if fixture.names()? != ["expected", "inputs"] {
        return Err(Error::invalid(
            "The smoke fixture must contain exactly inputs and expected directories",
        ));
    }
    let inputs = data_tree::directory_at(&fixture, "inputs")?;
    let expected = data_tree::directory_at(&fixture, "expected")?;
    file_tree(&inputs, &manifest["inputs"]["files"], true)?;
    file_tree(&expected, &manifest["outputs"], false)?;
    let raw = if inputs.stat("parameters.json")?.is_some() {
        local::decode(&inputs.read_data("parameters.json", local::JSON_LIMIT)?)?
    } else {
        json!({})
    };
    let parameters = crate::parameters::effective(&manifest["inputs"]["parameters"], &raw)
        .map_err(|_| Error::invalid("The smoke fixture parameters are invalid"))?;
    if canonical(&parameters)?.len() > crate::parameters::MAX_BYTES {
        return Err(Error::invalid(
            "The effective smoke fixture parameters exceed 1 MiB",
        ));
    }
    let seconds = smoke_seconds(&manifest["smoke_test_timeout_seconds"]).unwrap_or(120);
    Ok(Some(SmokeFixture {
        inputs,
        expected,
        parameters,
        budget: Duration::from_secs(seconds),
    }))
}

pub fn file_tree(root: &Dir, slots: &Value, parameters: bool) -> Result<SnapshotPlan> {
    let mut names = root.names()?;
    if parameters {
        names.retain(|name| name != "parameters.json");
    }
    let slots = slots
        .as_object()
        .ok_or_else(|| Error::invalid("Expected declared file slots"))?;
    let required = slots
        .iter()
        .all(|(name, slot)| slot["required"] == false || names.contains(name));
    let plan = SnapshotPlan::inspect(root, &names)?;
    if !required
        || names.iter().any(|name| {
            slots
                .get(name)
                .is_none_or(|slot| plan.kind(name) != Some(data_tree::declared_kind(slot)))
        })
        || plan.bytes > data_tree::MAX_TOTAL
    {
        return Err(Error::invalid(
            "The fixture tree differs from its declared inputs or outputs",
        ));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stage_reuses_only_a_verified_existing_digest() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let project = home.mkdir("project").unwrap();
        let releases = home.mkdir("releases").unwrap();
        let mut manifest = decode(include_bytes!(
            "../../../spec/examples/hello-world/author/publication.json"
        ))
        .unwrap();
        manifest["source"] = json!(["source/run"]);
        manifest["entrypoint"] = json!("source/run");
        project.write_json("publication.json", &manifest).unwrap();
        let source = project.mkdir("source").unwrap();
        source
            .write_new("run", b"#!/bin/sh\n", Mode::RUSR | Mode::XUSR)
            .unwrap();
        source
            .write_new("notes.txt", b"author notes", Mode::RUSR)
            .unwrap();
        let original = stage(&project, &releases).unwrap();
        let reused = stage(&project, &releases).unwrap();
        assert!(original.dir.same_directory(&reused.dir).unwrap());

        let installed_source = original.dir.child("source").unwrap();
        assert!(installed_source.stat("notes.txt").unwrap().is_none());
        for directory in [&original.dir, &installed_source] {
            directory
                .write_new("notes.txt", b"local notes", Mode::RUSR)
                .unwrap();
            assert!(stage(&project, &releases).is_err());
            assert!(Release::open(&releases, &original.digest).is_err());
            assert!(original.revalidate().is_err());
            assert_eq!(
                directory.read_data("notes.txt", 32).unwrap(),
                b"local notes"
            );
            directory.remove_file("notes.txt").unwrap();
        }
        Release::open(&releases, &original.digest).unwrap();

        let entrypoint = installed_source.path.join("run");
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o410)).unwrap();
        assert!(stage(&project, &releases).is_err());
        assert!(Release::open(&releases, &original.digest).is_err());
        assert!(original.revalidate().is_err());
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o500)).unwrap();
        Release::open(&releases, &original.digest).unwrap();

        installed_source.remove_file("run").unwrap();
        assert!(stage(&project, &releases).is_err());
        let retained = releases.child(&original.digest).unwrap();
        assert!(retained.same_directory(&original.dir).unwrap());
        assert!(
            retained
                .child("source")
                .unwrap()
                .stat("run")
                .unwrap()
                .is_none()
        );
        assert_eq!(releases.names().unwrap(), [original.digest]);
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn smoke_fixture_rejects_effective_parameters_one_byte_over_the_limit() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let project = home.mkdir("project").unwrap();
        let releases = home.mkdir("releases").unwrap();
        let mut manifest = decode(include_bytes!(
            "../../../spec/examples/hello-world/author/publication.json"
        ))
        .unwrap();
        manifest["smoke_test"] = json!("smoke");
        project
            .write_new("run", b"#!/bin/sh\n", Mode::RUSR | Mode::XUSR)
            .unwrap();
        let fixture = project.mkdir("smoke").unwrap();
        fixture.mkdir("inputs").unwrap();
        fixture
            .mkdir("expected")
            .unwrap()
            .write_new("hello.txt", b"Hello, world!\n", Mode::RUSR)
            .unwrap();

        let overhead = canonical(&json!({"message": ""})).unwrap().len();
        let fit = crate::parameters::MAX_BYTES - overhead;
        for extra in [0, 1] {
            let default = "x".repeat(fit + extra);
            manifest["inputs"]["parameters"]["properties"]["message"] =
                json!({"type": "string", "default": default});
            assert!(local::input_contract(&manifest["inputs"]));
            project.write_json("publication.json", &manifest).unwrap();
            let candidate = stage(&project, &releases);
            if extra == 0 {
                let staged = candidate.unwrap();
                let fixture = smoke_fixture(&staged.dir, &staged.manifest)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    canonical(&fixture.parameters).unwrap().len(),
                    crate::parameters::MAX_BYTES
                );
            } else {
                let error = candidate
                    .err()
                    .expect("stage rejected the oversized effective fixture");
                assert_eq!(
                    error.message,
                    "The effective smoke fixture parameters exceed 1 MiB"
                );
            }
        }
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn python_probe_and_launch_stay_bound_after_atomic_replacement() {
        check_prepared_python_survives(|root, _path| {
            root.write_new(
                "replacement",
                b"#!/bin/sh\nexit 5\n",
                Mode::RUSR | Mode::XUSR,
            )
            .unwrap();
            root.rename("replacement", root, "python3.12").unwrap();
        });
    }

    #[test]
    fn python_probe_and_launch_stay_bound_after_in_place_rewrite() {
        check_prepared_python_survives(|_root, path| {
            let before = path.metadata().unwrap();
            std::fs::write(path, b"#!/bin/sh\nexit 5\n").unwrap();
            let after = path.metadata().unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            assert_ne!(after.len(), before.len());
        });
    }

    fn check_prepared_python_survives(overwrite: impl FnOnce(&Dir, &Path)) {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let root = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let installed =
            python_path("python3.12").expect("tests require the documented Python 3.12");
        let path = root.path.join("python3.12");
        assert!(read_python(&path, io::sink()).is_err());
        std::fs::copy(installed, &path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let image = PythonImage::open(&path, &root).unwrap();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                (&image._sealed)
                    .write_all(b"mutation")
                    .unwrap_err()
                    .raw_os_error(),
                Some(rustix::io::Errno::PERM.raw_os_error())
            );
        }
        assert!(python_version(&image, &path, "3.11", &root).is_err());
        let version = python_version(&image, &path, "3.12", &root).unwrap();
        let runtime = Runtime::Python {
            path: path.clone(),
            identity: json!({
                "kind": "python", "version": version, "name": "python3.12", "sha256": image.sha256,
            }),
        };
        let script = root.path.join("run.py");
        root.write_new(
            "run.py",
            b"import csv,sys; print(sys.executable)\n",
            Mode::RUSR,
        )
        .unwrap();
        let mut launch = runtime.command(&script, &root).unwrap();

        // Both invocations have prepared launch images but have not yet spawned.
        std::fs::copy(&path, root.path.join("original")).unwrap();
        overwrite(&root, &path);
        assert!(runtime.command(&script, &root).is_err());
        assert_eq!(
            python_version(&image, &path, "3.12", &root).unwrap(),
            version
        );
        let output = launch.command.env_clear().output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, format!("{}\n", path.display()).as_bytes());

        root.rename("original", &root, "python3.12").unwrap();
        assert!(runtime.command(&script, &root).is_ok());
        drop((image, launch));
        std::fs::remove_dir_all(&root.path).unwrap();
    }
}
