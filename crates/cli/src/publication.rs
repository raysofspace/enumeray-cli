use crate::local::{self, Dir, canonical, decode, hash, portable, required_string, same_file};
use crate::submission::copy_hashed;
use crate::{Error, Result};
use rustix::fs::{FileType, Mode, Stat};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

pub struct Release {
    pub dir: Dir,
    pub digest: String,
    pub manifest: Value,
    pub entrypoint: String,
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
        })
    }

    pub fn candidate(&self) -> Value {
        json!({"digest": self.digest, "smoke_test": false,
            "description": self.manifest["description"].as_str().unwrap_or(""),
            "inputs": self.manifest["inputs"], "outputs": self.manifest["outputs"],
            "can_cancel": true, "execution_budget_seconds": null})
    }

    pub fn name(&self) -> Result<&str> {
        required_string(&self.manifest, "name")
    }

    pub fn revalidate(&self) -> Result<()> {
        let current = load_release(&self.dir, None)?;
        if current.digest != self.digest {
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
            if load_release(&existing, None)?.digest != prepared.digest {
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
}

fn load_release(root: &Dir, target: Option<&Dir>) -> Result<Prepared> {
    let before = root
        .stat("publication.json")?
        .ok_or_else(|| Error::invalid("Missing publication.json"))?;
    let original = root.read("publication.json", local::JSON_LIMIT)?;
    let manifest = decode(&original)?;
    let (source, entrypoint) = validate(&manifest)?;
    let mut walk = Inventory {
        root_identity: root.identity()?,
        entries: BTreeMap::new(),
        keys: BTreeSet::new(),
    };
    for path in &source {
        walk.select(root, target, "", path)?;
    }
    let after = root
        .stat("publication.json")?
        .ok_or_else(|| Error::local("The publication changed during staging"))?;
    if !same_file(&before, &after) || root.read("publication.json", local::JSON_LIMIT)? != original
    {
        return Err(Error::local("The publication changed during staging"));
    }
    if !walk
        .entries
        .get(&entrypoint)
        .is_some_and(|entry| entry["kind"] == "file" && entry["executable"] == true)
    {
        return Err(Error::invalid(
            "The entrypoint must be a staged executable file",
        ));
    }
    if let Some(target) = target {
        target.write_new("publication.json", &original, Mode::RUSR)?;
    }
    let entries: Vec<_> = walk.entries.into_values().collect();
    let digest = hash(&canonical(
        &json!({"manifest": manifest, "entries": entries, "runtime": {"kind": "executable"}}),
    )?);
    Ok(Prepared {
        digest,
        manifest,
        entrypoint,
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
    ];
    if manifest["schema_version"] != 1
        || !manifest
            .as_object()
            .is_some_and(|object| object.keys().all(|key| keys.contains(&key.as_str())))
        || !local::simple_contract(&manifest["inputs"])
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
