use crate::data_tree::{self, Kind};
use crate::local::{self, Dir, same_file};
use crate::submission::copy_hashed;
use crate::{Error, Result, terminal_line};
use rustix::fs::{FileType, Mode, Stat, fstat};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufWriter, Read, Write};

const OMISSIONS: &str = "omissions.jsonl";

struct Capture<'a> {
    snapshot: &'a Dir,
    omissions: Option<BufWriter<File>>,
    entries: Vec<Value>,
    witnessed: Vec<(String, OsString, Stat)>,
    complete: bool,
    remaining_bytes: u64,
    limits: LimitWarning,
}

struct Members {
    entries: BTreeMap<OsString, Stat>,
    collisions: BTreeSet<String>,
}

struct Candidate {
    stat: Stat,
    expected: Option<Kind>,
    parent_retained: bool,
}

#[derive(Default)]
pub(super) struct LimitWarning {
    cap: u64,
    eligible_entries: usize,
    eligible_bytes: u128,
    retained_entries: usize,
    retained_bytes: u64,
    entry_limit: bool,
    byte_limit: bool,
}

impl LimitWarning {
    pub(super) fn report(&self, run: &str, snapshot: &Dir) {
        let mut limits = Vec::new();
        if self.entry_limit {
            limits.push(format!("{} entries", data_tree::MAX_ENTRIES));
        }
        if self.byte_limit {
            limits.push(format!("{} bytes", self.cap));
        }
        if !limits.is_empty() {
            eprintln!(
                "Run {run} reached the output limits ({}). Eligible {} entries and {} bytes. \
                 Retained {} entries and {} bytes. Omitted {} entries. Private diagnostics {}",
                limits.join(", "),
                self.eligible_entries,
                self.eligible_bytes,
                self.retained_entries,
                self.retained_bytes,
                self.eligible_entries - self.retained_entries,
                terminal_line(&snapshot.path.join(OMISSIONS).to_string_lossy()),
            );
        }
    }
}

pub(super) fn freeze(
    source: Option<&Dir>,
    snapshot: &Dir,
    slots: &Map<String, Value>,
    cap: u64,
    succeeded: bool,
) -> Result<(Value, LimitWarning)> {
    let target = snapshot.mkdir_data_directory("bytes")?;
    let cap = cap.min(data_tree::MAX_TOTAL);
    let mut capture = Capture {
        snapshot,
        omissions: None,
        entries: Vec::new(),
        witnessed: Vec::new(),
        complete: succeeded,
        remaining_bytes: cap,
        limits: LimitWarning {
            cap,
            ..LimitWarning::default()
        },
    };
    if let Some(source) = source {
        capture.roots(source, &target, slots)?;
    } else {
        capture.omit("outputs", "The output root is unavailable or unsafe")?;
    }
    if let Some(journal) = &mut capture.omissions {
        journal.flush()?;
        journal.get_ref().sync_all()?;
    }
    capture
        .entries
        .sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
    target.sync()?;
    capture.limits.retained_entries = capture.entries.len();
    capture.limits.retained_bytes = cap - capture.remaining_bytes;
    Ok((
        json!({"complete": capture.complete, "entries": capture.entries}),
        capture.limits,
    ))
}

impl Capture<'_> {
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
            let mut pending = BTreeMap::new();
            for (name, slot) in slots
                .iter()
                .filter(|(_, declaration)| (declaration["required"] != false) == required)
            {
                let Some(stat) = members.entries.get(OsStr::new(name)) else {
                    if required {
                        self.omit(name, "Missing required output")?;
                    }
                    continue;
                };
                if members.collisions.contains(&local::folded(name)) {
                    self.omit(name, "Output names collide under case folding")?;
                    continue;
                }
                pending.insert(
                    name.to_owned(),
                    Candidate {
                        stat: *stat,
                        expected: Some(data_tree::declared_kind(slot)),
                        parent_retained: true,
                    },
                );
            }
            // A sibling can sort between a directory and its descendants.
            while let Some((path, candidate)) = pending.pop_first() {
                let (parent, name) = data_tree::split(&path);
                let folder = data_tree::directory_at(source, parent)?;
                self.visit(&folder, target, name, &path, candidate, &mut pending)?;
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
        candidate: Candidate,
        pending: &mut BTreeMap<String, Candidate>,
    ) -> Result<()> {
        let stat = &candidate.stat;
        if local::portable(path).is_err() {
            return self.omit(path, "Unsafe output path");
        }
        let kind = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            Kind::Directory
        } else if local::regular(stat) {
            Kind::File
        } else {
            return self.omit(
                path,
                "The output is not a directory or a singly linked regular file",
            );
        };
        if candidate.expected.is_some_and(|expected| expected != kind) {
            return self.omit(path, "The output kind differs from its declaration");
        }
        if !source.same_mount_at(name, stat)? {
            return self.omit(path, "The output crosses a mount boundary");
        }
        match kind {
            Kind::File => self.file(source, target, path, &candidate),
            Kind::Directory => self.directory(source, target, path, &candidate, pending),
        }
    }

    fn directory(
        &mut self,
        source: &Dir,
        target: &Dir,
        path: &str,
        candidate: &Candidate,
        pending: &mut BTreeMap<String, Candidate>,
    ) -> Result<()> {
        let (parent, name) = data_tree::split(path);
        let Some(folder) = source.readable_output_directory(name)? else {
            return self.omit(path, "The output directory is unreadable");
        };
        if !same_file(&candidate.stat, &folder.identity()?) || !source.same_mount_as(&folder)? {
            return Err(changed());
        }
        let members = self.members(&folder, path)?;
        let retained = self.fits(path, 0, candidate.parent_retained)?;
        if retained {
            let parent = data_tree::directory_at(target, parent)?;
            parent.mkdir(name)?.sync()?;
            parent.sync()?;
            self.entries
                .push(json!({"path": path, "kind": "directory"}));
        }
        for (child, evidence) in members.entries {
            let Some(name) = child.to_str() else {
                self.omit(
                    &format!("{path}/{}", child.to_string_lossy()),
                    "The output name is not UTF-8",
                )?;
                continue;
            };
            let relative = format!("{path}/{name}");
            if members.collisions.contains(&local::folded(name)) {
                self.omit(&relative, "Output names collide under case folding")?;
                continue;
            }
            pending.insert(
                relative,
                Candidate {
                    stat: evidence,
                    expected: None,
                    parent_retained: retained,
                },
            );
        }
        Ok(())
    }

    fn file(
        &mut self,
        source: &Dir,
        target: &Dir,
        path: &str,
        candidate: &Candidate,
    ) -> Result<()> {
        let (parent, name) = data_tree::split(path);
        let stat = &candidate.stat;
        let Some(file) = source.readable_output_file(name, stat)? else {
            return self.omit(path, "The output file is unreadable");
        };
        let observed = file.metadata()?.len();
        if observed > data_tree::MAX_FILE {
            return self.omit(
                path,
                &format!(
                    "The output has {observed} bytes and the per-file limit is {} bytes",
                    data_tree::MAX_FILE
                ),
            );
        }
        if !self.fits(path, observed, candidate.parent_retained)? {
            return Ok(());
        }
        let target = data_tree::directory_at(target, parent)?;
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

    fn fits(&mut self, path: &str, bytes: u64, parent_retained: bool) -> Result<bool> {
        self.limits.eligible_entries += 1;
        self.limits.eligible_bytes += u128::from(bytes);
        let reason = if !parent_retained {
            "parent_omitted"
        } else if self.entries.len() >= data_tree::MAX_ENTRIES {
            self.limits.entry_limit = true;
            "entry_limit"
        } else if bytes > self.remaining_bytes {
            self.limits.byte_limit = true;
            "byte_limit"
        } else {
            return Ok(true);
        };
        self.note_omission(path, reason)?;
        Ok(false)
    }

    fn omit(&mut self, path: &str, reason: &str) -> Result<()> {
        eprintln!("Could not retain output {}. {reason}", terminal_line(path));
        self.note_omission(path, reason)
    }

    fn note_omission(&mut self, path: &str, reason: &str) -> Result<()> {
        self.complete = false;
        if self.omissions.is_none() {
            self.omissions = Some(BufWriter::new(
                self.snapshot.create_file(OMISSIONS, Mode::RUSR)?,
            ));
        }
        let journal = self.omissions.as_mut().expect("an open omission journal");
        journal.write_all(&local::canonical(&json!({"path": path, "reason": reason}))?)?;
        journal.write_all(b"\n")?;
        Ok(())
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
    fn byte_limit_uses_full_paths_and_keeps_later_files_that_fit() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let source = home.mkdir("source").unwrap();
        let details = source.mkdir("a").unwrap();
        details.write_new("first", b"lost", Mode::RUSR).unwrap();
        details.write_new("zero", b"", Mode::RUSR).unwrap();
        source.write_new("a!", b"fits", Mode::RUSR).unwrap();
        source.write_new("z", b"ok\n", Mode::RUSR).unwrap();
        let slots = json!({"a":{"kind":"directory","required":false},
                           "a!":{"required":false}, "z":{"required":true}});
        let snapshot = home.mkdir("snapshot").unwrap();
        let (result, limits) = freeze(
            Some(&source),
            &snapshot,
            slots.as_object().unwrap(),
            7,
            true,
        )
        .unwrap();
        let entries = data_tree::inventory(&result["entries"], false).unwrap();
        assert_eq!(
            entries.iter().map(|entry| entry.path).collect::<Vec<_>>(),
            ["a", "a!", "a/zero", "z"]
        );
        assert_eq!(result["complete"], false);
        assert!(limits.byte_limit);
        assert_eq!(
            (
                limits.eligible_entries,
                limits.eligible_bytes,
                limits.retained_entries,
                limits.retained_bytes
            ),
            (5, 11, 4, 7)
        );
        let omitted = snapshot.read_data(OMISSIONS, 512).unwrap();
        assert_eq!(
            local::decode(&omitted).unwrap(),
            json!({"path":"a/first","reason":"byte_limit"})
        );
        assert_eq!(
            snapshot.child("bytes").unwrap().read_data("a!", 4).unwrap(),
            b"fits"
        );
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn entry_limit_preserves_required_and_parent_entries_at_the_real_boundary() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let source = home.mkdir("source").unwrap();
        let details = source.mkdir("a-details").unwrap();
        for index in (1..=9999).rev() {
            std::fs::write(details.path.join(format!("f{index:04}.txt")), b"a").unwrap();
        }
        source
            .write_new("z-report.txt", b"ok\n", Mode::RUSR)
            .unwrap();
        let slots = json!({"a-details":{"kind":"directory","required":false}, "z-report.txt":{}});
        let snapshot = home.mkdir("snapshot").unwrap();
        let (result, limits) = freeze(
            Some(&source),
            &snapshot,
            slots.as_object().unwrap(),
            20_000,
            true,
        )
        .unwrap();
        let entries = data_tree::inventory(&result["entries"], false).unwrap();
        assert_eq!(entries.len(), data_tree::MAX_ENTRIES);
        assert!(
            entries
                .iter()
                .zip(
                    std::iter::once("a-details".to_owned())
                        .chain((1..=9998).map(|index| format!("a-details/f{index:04}.txt")),)
                        .chain(std::iter::once("z-report.txt".to_owned()))
                )
                .all(|(entry, path)| entry.path == path)
        );
        assert_eq!(result["complete"], false);
        assert!(limits.entry_limit && !limits.byte_limit);
        assert_eq!(
            (
                limits.eligible_entries,
                limits.eligible_bytes,
                limits.retained_entries,
                limits.retained_bytes
            ),
            (10_001, 10_002, 10_000, 10_001)
        );
        assert_eq!(
            local::decode(&snapshot.read_data(OMISSIONS, 512).unwrap()).unwrap(),
            json!({"path":"a-details/f9999.txt","reason":"entry_limit"})
        );

        for index in 9998..=9999 {
            std::fs::remove_file(details.path.join(format!("f{index:04}.txt"))).unwrap();
        }
        let nested = details.mkdir("nested").unwrap();
        let excluded = nested.mkdir("excluded").unwrap();
        excluded
            .write_new("child", b"not retained", Mode::RUSR)
            .unwrap();
        let boundary = home.mkdir("boundary").unwrap();
        let (result, limits) = freeze(
            Some(&source),
            &boundary,
            slots.as_object().unwrap(),
            20_000,
            true,
        )
        .unwrap();
        let entries = data_tree::inventory(&result["entries"], false).unwrap();
        assert_eq!(entries.len(), data_tree::MAX_ENTRIES);
        assert_eq!(entries[9998].path, "a-details/nested");
        assert_eq!(entries[9999].path, "z-report.txt");
        assert!(limits.entry_limit && !limits.byte_limit);
        let omissions = boundary.read_data(OMISSIONS, 512).unwrap();
        let omissions: Vec<_> = omissions
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| local::decode(line).unwrap())
            .collect();
        assert_eq!(
            omissions,
            [
                json!({"path":"a-details/nested/excluded","reason":"entry_limit"}),
                json!({"path":"a-details/nested/excluded/child","reason":"parent_omitted"})
            ]
        );
        std::fs::remove_dir_all(&home.path).unwrap();
    }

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
        let (result, _) = freeze(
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
        let copied = target.child("bytes").unwrap().child("batch").unwrap();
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
        target.mkdir("bytes").unwrap();
        let slots = json!({"output": {"kind":"file"}});
        let Err(failure) = freeze(Some(&source), &target, slots.as_object().unwrap(), 10, true)
        else {
            panic!("a snapshot must start with a new bytes directory");
        };
        assert!(super::super::snapshot_pending(failure).retryable());
        std::fs::remove_dir(target.path.join("bytes")).unwrap();
        let (recovered, _) =
            freeze(Some(&source), &target, slots.as_object().unwrap(), 10, true).unwrap();
        assert_eq!(recovered["complete"], true);
        assert_eq!(
            target
                .child("bytes")
                .unwrap()
                .read_data("output", 5)
                .unwrap(),
            b"bytes"
        );
        std::fs::remove_dir_all(&home.path).unwrap();
    }
}
