use crate::data_tree::{self, Kind};
use crate::local::{self, Dir, same_file};
use crate::submission::copy_hashed;
use crate::{Error, Result, terminal_line};
use rustix::fs::{FileType, Mode, Stat, fstat};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Read;

struct Capture {
    entries: Vec<Value>,
    witnessed: Vec<(String, OsString, Stat)>,
    complete: bool,
    remaining_bytes: u64,
}

struct Members {
    entries: BTreeMap<OsString, Stat>,
    collisions: BTreeSet<String>,
}

pub(super) fn freeze(
    source: Option<&Dir>,
    target: &Dir,
    slots: &Map<String, Value>,
    cap: u64,
    succeeded: bool,
) -> Result<Value> {
    let mut capture = Capture {
        entries: Vec::new(),
        witnessed: Vec::new(),
        complete: succeeded,
        remaining_bytes: cap.min(data_tree::MAX_TOTAL),
    };
    if let Some(source) = source {
        capture.roots(source, target, slots)?;
    } else {
        capture.omit("outputs", "The output root is unavailable or unsafe");
    }
    capture
        .entries
        .sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
    target.sync()?;
    Ok(json!({"complete": capture.complete, "entries": capture.entries}))
}

impl Capture {
    fn roots(&mut self, source: &Dir, target: &Dir, slots: &Map<String, Value>) -> Result<()> {
        let root = source.identity()?;
        let members = self.members(source, "")?;
        for entry in members.entries.keys() {
            if !entry.to_str().is_some_and(|name| slots.contains_key(name)) {
                eprintln!(
                    "Ignored undeclared output {}",
                    terminal_line(&entry.to_string_lossy())
                );
            }
        }
        for required in [true, false] {
            for (name, slot) in slots
                .iter()
                .filter(|(_, declaration)| (declaration["required"] != false) == required)
            {
                let Some(stat) = members.entries.get(OsStr::new(name)) else {
                    if required {
                        self.omit(name, "Missing required output");
                    }
                    continue;
                };
                if members.collisions.contains(&local::folded(name)) {
                    self.omit(name, "Output names collide under case folding");
                    continue;
                }
                self.visit(
                    source,
                    target,
                    name,
                    name,
                    stat,
                    Some(data_tree::declared_kind(slot)),
                )?;
            }
        }
        self.recheck(source, &root)
    }

    fn members(&mut self, folder: &Dir, parent: &str) -> Result<Members> {
        let mut entries = BTreeMap::new();
        let mut folded = BTreeSet::new();
        let mut collisions = BTreeSet::new();
        for name in folder.raw_names()? {
            let stat = folder.stat(&name)?.ok_or_else(changed)?;
            if let Some(name) = name.to_str() {
                let key = local::folded(name);
                if !folded.insert(key.clone()) {
                    collisions.insert(key);
                }
            }
            self.witnessed.push((parent.to_owned(), name.clone(), stat));
            entries.insert(name, stat);
        }
        Ok(Members {
            entries,
            collisions,
        })
    }

    fn visit(
        &mut self,
        source: &Dir,
        target: &Dir,
        name: &str,
        path: &str,
        stat: &Stat,
        expected: Option<Kind>,
    ) -> Result<()> {
        if local::portable(path).is_err() {
            self.omit(path, "Unsafe output path");
            return Ok(());
        }
        let kind = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            Kind::Directory
        } else if local::regular(stat) {
            Kind::File
        } else {
            self.omit(
                path,
                "The output is not a directory or a singly linked regular file",
            );
            return Ok(());
        };
        if expected.is_some_and(|expected| expected != kind) {
            self.omit(path, "The output kind differs from its declaration");
            return Ok(());
        }
        if !source.same_mount_at(name, stat)? {
            self.omit(path, "The output crosses a mount boundary");
            return Ok(());
        }
        if self.entries.len() >= data_tree::MAX_ENTRIES {
            self.omit(path, "The output inventory exceeds 10000 entries");
            return Ok(());
        }
        match kind {
            Kind::File => self.file(source, target, name, path, stat),
            Kind::Directory => self.directory(source, target, name, path, stat),
        }
    }

    fn directory(
        &mut self,
        source: &Dir,
        target: &Dir,
        name: &str,
        path: &str,
        stat: &Stat,
    ) -> Result<()> {
        let Some(folder) = source.readable_output_directory(name)? else {
            self.omit(path, "The output directory is unreadable");
            return Ok(());
        };
        if !same_file(stat, &folder.identity()?) || !source.same_mount_as(&folder)? {
            return Err(changed());
        }
        let members = self.members(&folder, path)?;
        let destination = target.mkdir(name)?;
        self.entries
            .push(json!({"path": path, "kind": "directory"}));
        for (child, evidence) in members.entries {
            let Some(name) = child.to_str() else {
                self.omit(
                    &format!("{path}/{}", child.to_string_lossy()),
                    "The output name is not UTF-8",
                );
                continue;
            };
            let relative = format!("{path}/{name}");
            if members.collisions.contains(&local::folded(name)) {
                self.omit(&relative, "Output names collide under case folding");
                continue;
            }
            self.visit(&folder, &destination, name, &relative, &evidence, None)?;
        }
        destination.sync()
    }

    fn file(
        &mut self,
        source: &Dir,
        target: &Dir,
        name: &str,
        path: &str,
        stat: &Stat,
    ) -> Result<()> {
        let Some(file) = source.readable_output_file(name, stat)? else {
            self.omit(path, "The output file is unreadable");
            return Ok(());
        };
        let observed = file.metadata()?.len();
        if observed > data_tree::MAX_FILE {
            self.omit(
                path,
                &format!(
                    "The output has {observed} bytes and the per-file limit is {} bytes",
                    data_tree::MAX_FILE
                ),
            );
            return Ok(());
        }
        if observed > self.remaining_bytes {
            self.omit(
                path,
                &format!(
                    "The output has {observed} bytes and the remaining allowance is {} bytes",
                    self.remaining_bytes
                ),
            );
            return Ok(());
        }
        let mut frozen = target.create_file(name, Mode::RUSR)?;
        let (size, sha256) = copy_hashed((&file).take(observed), &mut frozen)?;
        if size != observed || !same_file(stat, &fstat(&file).map_err(|_| changed())?) {
            return Err(changed());
        }
        frozen.sync_all()?;
        target.sync()?;
        self.remaining_bytes -= size;
        self.entries
            .push(json!({"path": path, "kind": "file", "size": size, "sha256": sha256}));
        Ok(())
    }

    fn recheck(&self, source: &Dir, root: &Stat) -> Result<()> {
        if !same_file(root, &Dir::open(&source.path, false)?.identity()?) {
            return Err(changed());
        }
        for (parent, name, before) in &self.witnessed {
            let folder = data_tree::directory_at(source, parent)?;
            if !folder
                .stat(name)?
                .is_some_and(|observed| same_file(before, &observed))
            {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn omit(&mut self, path: &str, reason: &str) {
        self.complete = false;
        eprintln!("Could not retain output {}. {reason}", terminal_line(path));
    }
}

fn changed() -> Error {
    Error::local("The output tree changed while freezing")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn unsafe_and_oversized_children_keep_independent_sibling_bytes_and_empty_directories() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let source = home.mkdir("source").unwrap();
        let batch = source.mkdir("batch").unwrap();
        batch.mkdir("empty").unwrap().mkdir("leaf").unwrap();
        batch.write_new("good", b"verified", Mode::RUSR).unwrap();
        home.write_new("outside", b"outside", Mode::RUSR).unwrap();
        symlink(home.path.join("outside"), batch.path.join("link")).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(batch.path.join("pipe"))
                .status()
                .unwrap()
                .success()
        );
        batch
            .create_file("too-large", Mode::RUSR)
            .unwrap()
            .set_len(data_tree::MAX_FILE + 1)
            .unwrap();
        let target = home.mkdir("target").unwrap();
        let slots = json!({"batch":{"kind":"directory"}});
        let result = freeze(
            Some(&source),
            &target,
            slots.as_object().unwrap(),
            data_tree::MAX_TOTAL,
            true,
        )
        .unwrap();
        assert_eq!(
            result,
            json!({"complete":false, "entries":[
                {"path":"batch", "kind":"directory"}, {"path":"batch/empty", "kind":"directory"},
                {"path":"batch/empty/leaf", "kind":"directory"},
                {"path":"batch/good", "kind":"file", "size":8, "sha256":local::hash(b"verified")}
            ]})
        );
        let copied = target.child("batch").unwrap();
        assert_eq!(copied.names().unwrap(), ["empty", "good"]);
        assert_eq!(copied.read_data("good", 8).unwrap(), b"verified");
        assert_eq!(home.read_data("outside", 8).unwrap(), b"outside");
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn local_output_snapshot_write_failure_is_retryable_without_sealing_a_partial_result() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let source = home.mkdir("source").unwrap();
        source.write_new("output", b"bytes", Mode::RUSR).unwrap();
        let target = home.mkdir("target").unwrap();
        target.mkdir("output").unwrap();
        let slots = json!({"output": {"kind":"file"}});
        let failure =
            freeze(Some(&source), &target, slots.as_object().unwrap(), 10, true).unwrap_err();
        assert!(super::super::snapshot_pending(failure).retryable());
        std::fs::remove_dir(target.path.join("output")).unwrap();
        let recovered =
            freeze(Some(&source), &target, slots.as_object().unwrap(), 10, true).unwrap();
        assert_eq!(recovered["complete"], true);
        assert_eq!(target.read_data("output", 5).unwrap(), b"bytes");
        std::fs::remove_dir_all(&home.path).unwrap();
    }
}
