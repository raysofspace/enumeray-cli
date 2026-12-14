use crate::local::{self, Dir, required_id, required_number, required_string, same_file};
use crate::{Error, Result};
use rustix::fs::{FileType, Mode, Stat, fstat};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

pub const MAX_FILE: u64 = 167_772_160_000;
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_TOTAL: u64 = 1 << 40;

// Canonical entries have at most 1,024 path bytes. A file's fingerprint,
// UUID, size, punctuation and the separating comma fit in 192 bytes.
const MAX_METADATA: usize = 64 * 1024;
pub const MAX_INVENTORY_JSON_BYTES: usize = MAX_ENTRIES * (1024 + 192) + MAX_METADATA;
pub const MAX_OBSERVATION_JSON_BYTES: usize = MAX_INVENTORY_JSON_BYTES + MAX_METADATA;
pub const MAX_ASSIGNMENT_JSON_BYTES: usize = MAX_OBSERVATION_JSON_BYTES
    + MAX_INVENTORY_JSON_BYTES
    + crate::parameters::MAX_BYTES
    + MAX_METADATA;
pub const MAX_RUN_JSON_BYTES: usize = MAX_OBSERVATION_JSON_BYTES
    + 2 * MAX_INVENTORY_JSON_BYTES
    + 2 * crate::parameters::MAX_BYTES
    + MAX_METADATA;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
}

pub fn declared_kind(slot: &Value) -> Kind {
    if slot["kind"] == "directory" {
        Kind::Directory
    } else {
        Kind::File
    }
}

fn entry_kind(stat: &Stat) -> Option<Kind> {
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        Some(Kind::Directory)
    } else if local::regular(stat) {
        Some(Kind::File)
    } else {
        None
    }
}

pub fn path_error(message: &'static str, path: &str) -> Error {
    Error::invalid(message).with_details(json!({"input_path": path}))
}

pub fn limit_error(size: u64, ceiling: u64) -> Error {
    Error::new(
        2,
        "limit_exceeded",
        "Input inventory exceeds the byte limit",
    )
    .with_details(json!({"total_bytes": size, "max_input_bytes": ceiling}))
}

pub struct SnapshotPlan {
    root: Stat,
    entries: BTreeMap<String, Stat>,
    folded_paths: BTreeSet<String>,
    pub bytes: u64,
}

impl SnapshotPlan {
    pub fn inspect(root: &Dir, names: &[String]) -> Result<Self> {
        Self::inspect_checked(root, names, || Ok(()))
    }

    pub(crate) fn inspect_checked(
        root: &Dir,
        names: &[String],
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<Self> {
        check()?;
        let mut plan = Self {
            root: root.identity()?,
            entries: BTreeMap::new(),
            folded_paths: BTreeSet::new(),
            bytes: 0,
        };
        for name in names {
            plan.visit(root, name, name, &mut check)?;
        }
        Ok(plan)
    }

    fn visit(
        &mut self,
        parent: &Dir,
        name: &str,
        path: &str,
        check: &mut impl FnMut() -> Result<()>,
    ) -> Result<()> {
        check()?;
        local::portable(path).map_err(|_| path_error("Unsafe data path", path))?;
        if !self.folded_paths.insert(local::folded(path)) {
            return Err(path_error("Data paths collide under case folding", path));
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(Error::new(
                2,
                "limit_exceeded",
                "The inventory exceeds 10000 entries",
            ));
        }
        let stat = parent
            .stat(name)?
            .ok_or_else(|| path_error("Data entry disappeared", path))?;
        if stat.st_dev != self.root.st_dev || !parent.same_mount_at(name, &stat)? {
            return Err(path_error("Data entry crosses a mount boundary", path));
        }
        self.entries.insert(path.to_owned(), stat);
        match entry_kind(&stat) {
            Some(Kind::File) => {
                let size = u64::try_from(stat.st_size)
                    .map_err(|_| path_error("Invalid file length", path))?;
                if size > MAX_FILE {
                    return Err(
                        limit_error(size, MAX_FILE).with_details(json!({"input_path": path}))
                    );
                }
                self.bytes = self
                    .bytes
                    .checked_add(size)
                    .ok_or_else(|| limit_error(u64::MAX, MAX_TOTAL))?;
            }
            Some(Kind::Directory) => {
                let dir = parent.child(name)?;
                if !same_file(&stat, &dir.identity()?) || !parent.same_mount_as(&dir)? {
                    return Err(path_error("Directory changed during inspection", path));
                }
                for name in dir.names_checked(&mut *check)? {
                    self.visit(&dir, &name, &format!("{path}/{name}"), check)?;
                }
            }
            None => {
                return Err(path_error(
                    "Expected a directory or a singly linked regular file",
                    path,
                ));
            }
        }
        Ok(())
    }

    pub fn kind(&self, path: &str) -> Option<Kind> {
        self.entries.get(path).and_then(entry_kind)
    }

    pub(crate) fn matches_inventory(&self, expected: &[Entry<'_>]) -> bool {
        self.len() == expected.len()
            && expected.iter().all(|entry| {
                self.kind(entry.path)
                    == Some(if entry.file.is_some() {
                        Kind::File
                    } else {
                        Kind::Directory
                    })
            })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub(crate) fn staged_identity(&self, parameters: &Stat) -> String {
        use std::fmt::Write as _;

        let mut evidence = String::new();
        let members = [("", &self.root), ("parameters.json", parameters)]
            .into_iter()
            .chain(
                self.entries
                    .iter()
                    .map(|(path, stat)| (path.as_str(), stat)),
            );
        for (path, stat) in members {
            let _ = writeln!(
                evidence,
                "{path}\t{}:{}:{}:{}:{}:{}:{}:{}:{}",
                stat.st_dev,
                stat.st_ino,
                stat.st_mode,
                stat.st_nlink,
                stat.st_size,
                stat.st_mtime,
                stat.st_mtime_nsec,
                stat.st_ctime,
                stat.st_ctime_nsec
            );
        }
        local::hash(evidence.as_bytes())
    }

    pub fn freeze(&self, source: &Dir, target: &Dir, roots: &[String]) -> Result<Vec<Value>> {
        let mut entries = Vec::with_capacity(self.entries.len());
        for (path, before) in &self.entries {
            let (folder, name) = split(path);
            let to = directory_at(target, folder)?;
            if entry_kind(before) == Some(Kind::Directory) {
                to.mkdir(name)?;
                entries.push(json!({"path": path, "kind": "directory"}));
                continue;
            }
            let from = directory_at(source, folder)?;
            let read = from.data_file(name)?;
            let opened =
                fstat(&read).map_err(|_| path_error("Could not check the opened file", path))?;
            if !same_file(before, &opened) || !from.same_mount_at(name, &opened)? {
                return Err(path_error("File changed before freezing", path));
            }
            let expected = before.st_size as u64;
            let mut frozen = to.create_file(name, Mode::RUSR)?;
            let (size, sha256) =
                crate::submission::copy_hashed((&read).take(expected), &mut frozen)?;
            let after =
                fstat(&read).map_err(|_| path_error("Could not recheck the opened file", path))?;
            if size != expected || !same_file(before, &after) {
                return Err(path_error("File changed while freezing", path));
            }
            frozen.sync_all()?;
            to.sync()?;
            entries.push(json!({"path": path, "kind": "file", "size": size, "sha256": sha256}));
        }
        let check = Self::inspect(source, roots)?;
        let bound = Dir::open(&source.path, false)?.identity()?;
        if !same_file(&self.root, &bound)
            || !same_file(&self.root, &check.root)
            || self.entries.len() != check.entries.len()
            || !self.entries.iter().all(|(path, stat)| {
                check
                    .entries
                    .get(path)
                    .is_some_and(|new| same_file(stat, new))
            })
        {
            return Err(path_error("Data tree changed while freezing", "inputs"));
        }
        target.sync()?;
        Ok(entries)
    }
}

pub struct Fingerprint<'a> {
    pub size: u64,
    pub digest: &'a str,
    pub blob: Option<&'a str>,
}

pub struct Entry<'a> {
    pub path: &'a str,
    pub file: Option<Fingerprint<'a>>,
}

pub fn inventory(value: &Value, blobs: bool) -> Result<Vec<Entry<'_>>> {
    let rows = value
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid data inventory"))?;
    if rows.len() > MAX_ENTRIES {
        return Err(Error::invalid("Data inventory exceeds 10000 entries"));
    }
    let mut previous = "";
    let mut folded = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut blob_ids = BTreeSet::new();
    let mut entries = Vec::with_capacity(rows.len());
    let mut total = 0u64;
    for row in rows {
        let path = required_string(row, "path")?;
        local::portable(path)?;
        let (parent, _) = split(path);
        if path <= previous
            || !folded.insert(local::folded(path))
            || (!parent.is_empty() && !directories.contains(parent))
        {
            return Err(Error::invalid(
                "Conflicting paths or missing parent directories in the data inventory",
            ));
        }
        previous = path;
        let fields = row.as_object().map_or(0, |row| row.len());
        let file = match row["kind"].as_str() {
            Some("directory") if fields == 2 => {
                directories.insert(path);
                None
            }
            Some("file") if fields == if blobs { 5 } else { 4 } => {
                let size = required_number(row, "size")?;
                let digest = required_string(row, "sha256")?;
                if size > MAX_FILE || digest.len() != 64 || !local::lower_hex(digest) {
                    return Err(Error::invalid("Invalid inventory file fingerprint"));
                }
                total = total.checked_add(size).ok_or_else(Error::corruption)?;
                let blob = blobs.then(|| required_id(row, "blob_id")).transpose()?;
                if blob.is_some_and(|id| !blob_ids.insert(id)) {
                    return Err(Error::invalid("Blob references must be distinct"));
                }
                Some(Fingerprint { size, digest, blob })
            }
            _ => return Err(Error::invalid("Invalid inventory entry")),
        };
        entries.push(Entry { path, file });
    }
    if total > MAX_TOTAL {
        return Err(Error::invalid(
            "Inventory exceeds the maximum total file size",
        ));
    }
    Ok(entries)
}

pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub fn directory_at(root: &Dir, path: &str) -> Result<Dir> {
    let mut current = root.child(".")?;
    for component in path.split('/').filter(|part| !part.is_empty()) {
        let next = current.child(component)?;
        if !current.same_mount_as(&next)? {
            return Err(Error::local("Data path crosses a mount boundary"));
        }
        current = next;
    }
    Ok(current)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn directory_paths_cannot_cross_the_open_root_mount() {
        let root = Dir::open(std::path::Path::new("/"), false).unwrap();
        let proc = root.child("proc").unwrap();
        assert!(!root.same_mount_as(&proc).unwrap());
        assert!(directory_at(&root, "proc").is_err());
        // A chosen root can itself be on a different mount.
        let process = std::process::id().to_string();
        assert!(directory_at(&proc, &process).is_ok());
        // The Docker fixture mounts /proc/sys separately on the same device.
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let mounted = |path| {
            mountinfo
                .lines()
                .any(|line| line.split_whitespace().nth(4) == Some(path))
        };
        if mounted("/proc/sys") {
            let sys = proc.child("sys").unwrap();
            assert!(!proc.same_mount_as(&sys).unwrap());
            assert!(directory_at(&proc, "sys").is_err());
        }
        if mounted("/etc/hosts") {
            let etc = root.child("etc").unwrap();
            assert!(etc.data_file("hosts").is_err());
            assert!(etc.read_data("hosts", MAX_RUN_JSON_BYTES).is_err());
        }
    }
}
