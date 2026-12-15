use crate::{Error, Result};
use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const JSON_LIMIT: usize = 8 * 1024 * 1024;

pub fn decode(bytes: &[u8]) -> Result<Value> {
    struct Strict;
    impl<'de> DeserializeSeed<'de> for Strict {
        type Value = Value;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Value, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Strict {
        type Value = Value;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("finite JSON without duplicate object names")
        }

        fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<Value, E> {
            Ok(value.into())
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Value, E> {
            Ok(value.into())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<Value, E> {
            if value.unsigned_abs() > 9_007_199_254_740_991 {
                return Err(E::custom("integer is outside the safe JSON range"));
            }
            Ok(value.into())
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<Value, E> {
            let value = i64::try_from(value).map_err(|_| E::custom("integer out of range"))?;
            self.visit_i64(value)
        }

        fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<Value, E> {
            if !value.is_finite() || (value.fract() == 0.0 && value.abs() > 9_007_199_254_740_991.0)
            {
                return Err(E::custom("number is outside the safe JSON range"));
            }
            Ok(value.into())
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut source: A,
        ) -> std::result::Result<Value, A::Error> {
            let mut list = Vec::new();
            while let Some(value) = source.next_element_seed(Strict)? {
                list.push(value);
            }
            Ok(list.into())
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut source: A,
        ) -> std::result::Result<Value, A::Error> {
            let mut map = Map::new();
            while let Some(key) = source.next_key::<String>()? {
                if map.contains_key(&key) {
                    return Err(A::Error::custom("duplicate object member"));
                }
                map.insert(key, source.next_value_seed(Strict)?);
            }
            Ok(map.into())
        }
    }

    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let value = Strict
        .deserialize(&mut parser)
        .map_err(|_| Error::invalid("Invalid JSON"))?;
    parser.end().map_err(|_| Error::invalid("Invalid JSON"))?;
    Ok(value)
}

pub fn canonical(value: &Value) -> Result<Vec<u8>> {
    serde_json_canonicalizer::to_vec(value).map_err(|_| Error::invalid("Invalid canonical JSON"))
}

pub fn now() -> Result<String> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| Error::local("Could not format the current time"))
}

pub fn run_stamp() -> Result<String> {
    OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour][minute][second].[subsecond digits:3]Z"
        ))
        .map_err(|_| Error::local("Could not format the run time"))
}

pub fn hash(bytes: &[u8]) -> String {
    encode_hex(&Sha256::digest(bytes))
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(char::from(HEX[usize::from(byte >> 4)]));
        result.push(char::from(HEX[usize::from(byte & 15)]));
    }
    result
}

pub fn unique() -> String {
    Uuid::new_v4().to_string()
}

pub fn uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

pub fn share_ref(value: &str) -> bool {
    value
        .strip_prefix("sh_")
        .is_some_and(|s| s.len() == 32 && lower_hex(s))
}

pub fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub fn folded(value: &str) -> String {
    value.case_fold().nfc().collect()
}

pub fn portable(value: &str) -> Result<()> {
    let bad = || Error::invalid("Unsafe inventory path");
    if value.is_empty() || value.len() > 1024 || !value.nfc().eq(value.chars()) {
        return Err(bad());
    }
    for (index, part) in value.split('/').enumerate() {
        if index >= 32
            || part.is_empty()
            || part.len() > 255
            || part == "."
            || part == ".."
            || part.ends_with([' ', '.'])
            || part
                .chars()
                .any(|c| c.is_control() || ":*?\"<>|\\".contains(c))
        {
            return Err(bad());
        }
        let name = folded(part);
        let stem = name.split('.').next().unwrap_or_default();
        let device = matches!(stem, "con" | "prn" | "aux" | "nul")
            || ["com", "lpt"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|n| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'))
            });
        if device
            || matches!(
                name.as_str(),
                ".enumeray" | ".git" | ".hg" | ".svn" | ".ssh"
            )
        {
            return Err(bad());
        }
    }
    Ok(())
}

pub fn resolve(base: &Path, path: &Path) -> PathBuf {
    let combined = base.join(path);
    let mut absolute = PathBuf::from("/");
    for part in combined.components() {
        match part {
            Component::Normal(name) => absolute.push(name),
            Component::ParentDir => {
                absolute.pop();
            }
            _ => {}
        }
    }
    absolute
}

fn map_fs<T>(result: rustix::io::Result<T>) -> Result<T> {
    result.map_err(|error| {
        Error::local("Could not access a safe local path").with_local_io(&error.into())
    })
}

pub struct Dir {
    file: File,
    pub path: PathBuf,
}

impl Dir {
    pub fn open(path: &Path, create: bool) -> Result<Self> {
        Self::open_checked(path, create, |_, _| Ok(()))
    }

    pub(crate) fn open_checked(
        path: &Path,
        create: bool,
        check: impl Fn(&Self, Option<&OsStr>) -> Result<()>,
    ) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::invalid("Expected an absolute local path"));
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = map_fs(fs::open("/", flags, Mode::empty()))?;
        let mut dir = Self {
            file: root.into(),
            path: PathBuf::from("/"),
        };
        for part in path.components() {
            match part {
                Component::RootDir => {}
                Component::Normal(name) => {
                    check(&dir, Some(name))?;
                    dir = if create {
                        dir.ensure(name)?
                    } else {
                        dir.child(name)?
                    }
                }
                _ => return Err(Error::invalid("Expected a normalized local path")),
            }
        }
        check(&dir, None)?;
        Ok(dir)
    }

    pub fn open_optional(path: &Path) -> Result<Option<Self>> {
        if !path.is_absolute() {
            return Err(Error::invalid("Expected an absolute local path"));
        }
        let mut current = Self::open(Path::new("/"), false)?;
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) if current.stat(name)?.is_none() => return Ok(None),
                Component::Normal(name) => current = current.child(name)?,
                _ => return Err(Error::invalid("Expected a normalized local path")),
            }
        }
        Ok(Some(current))
    }

    pub fn child(&self, name: impl AsRef<OsStr>) -> Result<Self> {
        let name = name.as_ref();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = map_fs(fs::openat(&self.file, name, flags, Mode::empty()))?;
        Ok(Self {
            file: file.into(),
            path: if name == "." {
                self.path.clone()
            } else {
                self.path.join(name)
            },
        })
    }

    pub fn mkdir(&self, name: &str) -> Result<Self> {
        map_fs(self.create_directory(name))?;
        self.sync()?;
        self.child(name)
    }

    pub(crate) fn mkdir_unsynced_data_directory(&self, name: &str) -> Result<Self> {
        map_fs(self.create_directory(name))?;
        self.check_data_directory(self.child(name)?)
    }

    fn create_directory(&self, name: &str) -> rustix::io::Result<()> {
        fs::mkdirat(&self.file, name, Mode::RUSR | Mode::WUSR | Mode::XUSR)
    }

    pub fn ensure(&self, name: impl AsRef<OsStr>) -> Result<Self> {
        let name = name.as_ref();
        match fs::mkdirat(&self.file, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => self.sync()?,
            Err(rustix::io::Errno::EXIST) => {}
            error => map_fs(error)?,
        }
        self.child(name)
    }

    pub(crate) fn ensure_data_directory(&self, name: &str) -> Result<Self> {
        self.check_data_directory(self.ensure(name)?)
    }

    pub(crate) fn mkdir_data_directory(&self, name: &str) -> Result<Self> {
        self.check_data_directory(self.mkdir(name)?)
    }

    pub(crate) fn mkdir_data_directory_if_permitted(&self, name: &str) -> Result<Option<Self>> {
        match self.create_directory(name) {
            Err(rustix::io::Errno::ACCESS | rustix::io::Errno::PERM | rustix::io::Errno::ROFS) => {
                return Ok(None);
            }
            result => map_fs(result)?,
        }
        self.sync()?;
        self.check_data_directory(self.child(name)?).map(Some)
    }

    fn check_data_directory(&self, opened: Self) -> Result<Self> {
        if !self.same_mount_as(&opened)? {
            return Err(Error::local("Data path crosses a mount boundary"));
        }
        Ok(opened)
    }

    pub fn stat(&self, name: impl AsRef<OsStr>) -> Result<Option<fs::Stat>> {
        match fs::statat(&self.file, name.as_ref(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            error => map_fs(error).map(Some),
        }
    }

    pub fn names(&self) -> Result<Vec<String>> {
        self.names_checked(|| Ok(()))
    }

    pub(crate) fn names_checked(&self, check: impl FnMut() -> Result<()>) -> Result<Vec<String>> {
        self.raw_names_checked(check)?
            .into_iter()
            .map(|name| {
                name.into_string()
                    .map_err(|_| Error::invalid("File name is not UTF-8"))
            })
            .collect()
    }

    pub(crate) fn raw_names(&self) -> Result<Vec<OsString>> {
        self.raw_names_checked(|| Ok(()))
    }

    fn raw_names_checked(&self, mut check: impl FnMut() -> Result<()>) -> Result<Vec<OsString>> {
        check()?;
        let mut names = Vec::new();
        for entry in map_fs(fs::Dir::read_from(&self.file))? {
            let entry = map_fs(entry)?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
            check()?;
        }
        names.sort();
        check()?;
        Ok(names)
    }

    pub fn identity(&self) -> Result<fs::Stat> {
        map_fs(fs::fstat(&self.file))
    }

    pub(crate) fn same_directory(&self, other: &Self) -> Result<bool> {
        let left = self.identity()?;
        let right = other.identity()?;
        Ok((left.st_dev, left.st_ino) == (right.st_dev, right.st_ino))
    }

    pub(crate) fn contains_directory(&self, other: &Self) -> Result<bool> {
        let mut current = other.child(".")?;
        loop {
            if self.same_directory(&current)? {
                return Ok(true);
            }
            let parent = current.child("..")?;
            if current.same_directory(&parent)? {
                return Ok(false);
            }
            current = parent;
        }
    }

    pub fn same_mount_at(&self, name: &str, observed: &fs::Stat) -> Result<bool> {
        if self.identity()?.st_dev != observed.st_dev {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        {
            // A bind mount can retain the original device number.
            let mask = fs::StatxFlags::MNT_ID;
            let root = map_fs(fs::statx(&self.file, "", AtFlags::EMPTY_PATH, mask))?;
            let entry = map_fs(fs::statx(&self.file, name, AtFlags::SYMLINK_NOFOLLOW, mask))?;
            Ok((root.stx_mask & entry.stx_mask & mask.bits()) != 0
                && root.stx_mnt_id == entry.stx_mnt_id)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            Ok(true)
        }
    }

    fn same_data_mount(&self, file: &File) -> Result<bool> {
        let same_device = self.identity()?.st_dev == map_fs(fs::fstat(file))?.st_dev;
        #[cfg(target_os = "linux")]
        {
            if !same_device {
                return Ok(false);
            }
            let mask = fs::StatxFlags::MNT_ID;
            let root = map_fs(fs::statx(&self.file, "", AtFlags::EMPTY_PATH, mask))?;
            let opened = map_fs(fs::statx(file, "", AtFlags::EMPTY_PATH, mask))?;
            Ok((root.stx_mask & opened.stx_mask & mask.bits()) != 0
                && root.stx_mnt_id == opened.stx_mnt_id)
        }
        #[cfg(not(target_os = "linux"))]
        Ok(same_device)
    }

    pub fn same_mount_as(&self, child: &Dir) -> Result<bool> {
        self.same_data_mount(&child.file)
    }

    pub(crate) fn readable_output_directory(&self, name: &str) -> Result<Option<Self>> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(
            readable(fs::openat(&self.file, name, flags, Mode::empty()))?.map(|file| Self {
                file: file.into(),
                path: self.path.join(name),
            }),
        )
    }

    pub(crate) fn readable_output_file(
        &self,
        name: &str,
        before: &fs::Stat,
    ) -> Result<Option<File>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let Some(file) = readable(fs::openat(&self.file, name, flags, Mode::empty()))? else {
            return Ok(None);
        };
        let opened = map_fs(fs::fstat(&file))?;
        let file = File::from(file);
        if !regular(&opened) || !same_file(before, &opened) || !self.same_data_mount(&file)? {
            return Err(Error::local("Output file changed before freezing"));
        }
        Ok(Some(file))
    }

    pub fn data_file(&self, name: &str) -> Result<File> {
        let file = self.file(name)?;
        if !self.same_data_mount(&file)? {
            return Err(Error::invalid("Data file crosses a mount boundary"));
        }
        Ok(file)
    }

    pub fn file(&self, name: &str) -> Result<File> {
        self.open_regular(name, OFlags::RDONLY)
    }

    pub fn append_file(&self, name: &str) -> Result<File> {
        let file = self.open_regular(name, OFlags::WRONLY | OFlags::APPEND)?;
        if !self.same_data_mount(&file)? {
            return Err(Error::invalid("Data file crosses a mount boundary"));
        }
        Ok(file)
    }

    pub(crate) fn update_file(&self, name: &str) -> Result<File> {
        let file = self.open_regular(name, OFlags::RDWR)?;
        if !self.same_data_mount(&file)? {
            return Err(Error::invalid("Transfer file crosses a mount boundary"));
        }
        Ok(file)
    }

    fn open_regular(&self, name: &str, access: OFlags) -> Result<File> {
        self.checked_regular(name, access)?
            .ok_or_else(|| Error::local("Local file changed while opening"))
    }

    fn checked_regular(&self, name: &str, access: OFlags) -> Result<Option<File>> {
        let stat = self
            .stat(name)?
            .ok_or_else(|| Error::local("Required local file is missing"))?;
        if !regular(&stat) {
            return Err(Error::invalid("Expected a regular file with one link"));
        }
        let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = map_fs(fs::openat(&self.file, name, flags, Mode::empty()))?;
        let opened = map_fs(fs::fstat(&fd))?;
        if !regular(&opened) || !same_file(&stat, &opened) {
            return Ok(None);
        }
        Ok(Some(fd.into()))
    }

    pub fn read(&self, name: &str, max: usize) -> Result<Vec<u8>> {
        Self::read_limited(self.file(name)?, max)
    }

    pub fn read_data(&self, name: &str, max: usize) -> Result<Vec<u8>> {
        Self::read_limited(self.data_file(name)?, max)
    }

    fn read_limited(file: File, max: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.take(max as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(Error::invalid("Local file exceeds the supported size"));
        }
        Ok(bytes)
    }

    pub fn json(&self, name: &str) -> Result<Value> {
        self.json_bounded(name, JSON_LIMIT)
    }

    pub fn json_bounded(&self, name: &str, max: usize) -> Result<Value> {
        decode(&self.read(name, max)?)
    }

    pub(crate) fn live_json(&self, name: &str) -> Result<Value> {
        self.live_json_bounded(name, JSON_LIMIT)
    }

    pub(crate) fn live_json_bounded(&self, name: &str, max: usize) -> Result<Value> {
        // If an atomic record replacement races stat/open, retry the same file checks.
        for _ in 0..4 {
            if let Some(file) = self.checked_regular(name, OFlags::RDONLY)? {
                if !self.same_data_mount(&file)? {
                    return Err(Error::invalid("Live record crosses a mount boundary"));
                }
                return decode(&Self::read_limited(file, max)?);
            }
        }
        Err(Error::local("Live record changed repeatedly while opening"))
    }

    pub fn open_lock(&self, name: &str) -> Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = map_fs(fs::openat(&self.file, name, flags, Mode::RUSR | Mode::WUSR))?;
        if !regular(&map_fs(fs::fstat(&file))?) {
            return Err(Error::invalid("Unsafe lock file"));
        }
        Ok(file.into())
    }

    pub fn lock(&self, name: &str) -> Result<File> {
        let file = self.open_lock(name)?;
        fs::flock(&file, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::local("Another process is using this local state"))?;
        Ok(file)
    }

    pub(crate) fn wait_for_lock(&self, name: &str) -> Result<File> {
        let file = self.open_lock(name)?;
        loop {
            match fs::flock(&file, FlockOperation::LockExclusive) {
                Err(rustix::io::Errno::INTR) => continue,
                result => map_fs(result)?,
            }
            let locked = map_fs(fs::fstat(&file))?;
            if !self
                .stat(name)?
                .is_some_and(|visible| same_file(&locked, &visible))
            {
                return Err(Error::local("The lock changed while waiting"));
            }
            return Ok(file);
        }
    }

    pub(crate) fn lock_until(&self, name: &str, deadline: Instant) -> Result<Option<File>> {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let file = self.open_lock(name)?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            if self.try_acquire_lock(name, &file)? {
                return Ok((Instant::now() < deadline).then_some(file));
            }
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    /// Keep the exclusive advisory lock for the lifetime of this directory handle.
    pub(crate) fn try_lock_directory(&self) -> Result<bool> {
        match fs::flock(&self.file, FlockOperation::NonBlockingLockExclusive) {
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
            result => map_fs(result).map(|()| true),
        }
    }

    pub(crate) fn try_lock(&self, name: &str) -> Result<Option<File>> {
        let file = self.open_lock(name)?;
        Ok(self.try_acquire_lock(name, &file)?.then_some(file))
    }

    fn try_acquire_lock(&self, name: &str, file: &File) -> Result<bool> {
        match fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(false),
            result => map_fs(result)?,
        }
        let locked = map_fs(fs::fstat(file))?;
        if !self
            .stat(name)?
            .is_some_and(|visible| same_file(&locked, &visible))
        {
            return Err(Error::local("The collection lock changed while waiting"));
        }
        Ok(true)
    }

    pub fn sync(&self) -> Result<()> {
        self.file.sync_all().map_err(Into::into)
    }

    pub fn rename(&self, from: &str, target: &Self, to: &str) -> Result<()> {
        map_fs(fs::renameat(&self.file, from, &target.file, to))?;
        target.sync()?;
        if self.path != target.path {
            self.sync()?;
        }
        Ok(())
    }

    pub fn create_file(&self, name: &str, mode: Mode) -> Result<File> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(map_fs(fs::openat(&self.file, name, flags, mode))?.into())
    }

    pub fn private_scratch(&self) -> Result<File> {
        let name = format!(".scratch-{}", Uuid::new_v4());
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = map_fs(fs::openat(
            &self.file,
            name.as_str(),
            flags,
            Mode::RUSR | Mode::WUSR,
        ))?;
        // Remove the name before writing bytes so the snapshot cannot be replaced or reopened.
        self.remove_file(&name)?;
        Ok(file.into())
    }

    pub fn write_new(&self, name: &str, bytes: &[u8], mode: Mode) -> Result<()> {
        let mut file = self.create_file(name, mode)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        self.sync()
    }

    pub fn write_private_file(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if self.install_private_file(name, bytes)? {
            Ok(())
        } else {
            Err(Error::local("A private record already exists"))
        }
    }

    pub fn install_private_file(&self, name: &str, bytes: &[u8]) -> Result<bool> {
        let staging = format!(".record-{}", Uuid::new_v4());
        let mode = Mode::RUSR | Mode::WUSR;
        let mut file = self.create_file(&staging, mode)?;
        let result = (|| {
            // Correct for a restrictive inherited umask before putting bytes on disk.
            map_fs(fs::fchmod(&file, mode))?;
            let stat = map_fs(fs::fstat(&file))?;
            if !regular(&stat) || stat.st_mode & 0o7777 != 0o600 {
                return Err(Error::local("Could not secure the new private file (0600)"));
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            self.install_exclusive(&staging, self, name)
        })();
        if !matches!(result, Ok(true)) {
            let _ = self.remove_file(&staging);
        }
        result
    }

    pub fn write_json(&self, name: &str, value: &Value) -> Result<()> {
        if self.stat(name)?.is_some_and(|stat| !regular(&stat)) {
            return Err(Error::invalid("Unsafe record destination"));
        }
        let staging = format!(".record-{}", Uuid::new_v4());
        let result = self
            .write_new(&staging, &canonical(value)?, Mode::RUSR | Mode::WUSR)
            .and_then(|()| self.rename(&staging, self, name));
        if result.is_err() {
            let _ = self.remove_file(&staging);
        }
        result
    }

    pub fn is_bound_to(&self, parent: &Self, name: impl AsRef<OsStr>) -> Result<bool> {
        let expected = self.identity()?;
        Ok(parent.stat(name)?.is_some_and(|current| {
            expected.st_dev == current.st_dev && expected.st_ino == current.st_ino
        }))
    }

    pub fn install_exclusive(&self, staging: &str, target: &Self, name: &str) -> Result<bool> {
        match fs::renameat_with(
            &self.file,
            staging,
            &target.file,
            name,
            fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => return Ok(false),
            error => map_fs(error)?,
        }
        self.sync()?;
        if self.path != target.path {
            target.sync()?;
        }
        Ok(true)
    }

    pub(crate) fn install_owned_directory(
        &self,
        staging: &str,
        owned: &Self,
        target: &Self,
        name: &str,
    ) -> Result<Option<Self>> {
        let opened = self.open_owned_directory(staging, owned)?;
        if !self.install_exclusive(staging, target, name)? {
            return Ok(None);
        }
        target.open_owned_directory(name, &opened).map(Some)
    }

    pub(crate) fn open_owned_directory(&self, name: &str, owned: &Self) -> Result<Self> {
        let opened = self.child(name)?;
        if !owned.same_directory(&opened)?
            || !self.same_mount_as(&opened)?
            || !owned.same_mount_as(&opened)?
        {
            return Err(Error::new(
                1,
                "integrity_error",
                "The directory no longer matches the staged directory",
            ));
        }
        Ok(opened)
    }

    pub(crate) fn discard_staged_directory(&self, name: &str, owned: &Self) -> Result<()> {
        if self.stat(name)?.is_some() {
            let opened = self.open_owned_directory(name, owned)?;
            self.discard_tree(name, &opened)?;
        }
        Ok(())
    }

    pub fn remove_file(&self, name: &str) -> Result<()> {
        map_fs(fs::unlinkat(&self.file, name, AtFlags::empty()))
    }

    pub fn discard_tree(&self, name: impl AsRef<OsStr>, owned: &Self) -> Result<()> {
        let name = name.as_ref();
        if !owned.is_bound_to(self, name)? || !self.same_mount_as(owned)? {
            return Err(Error::local(
                "The private staging directory changed before cleanup",
            ));
        }
        for entry in owned.raw_names()? {
            let Some(stat) = owned.stat(&entry)? else {
                continue;
            };
            if fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::Directory {
                let child = owned.child(&entry)?;
                if !same_file(&stat, &child.identity()?) {
                    return Err(Error::local(
                        "A private staging entry changed before cleanup",
                    ));
                }
                owned.discard_tree(&entry, &child)?;
            } else {
                map_fs(fs::unlinkat(&owned.file, &entry, AtFlags::empty()))?;
            }
        }
        if !owned.is_bound_to(self, name)? {
            return Err(Error::local(
                "The private staging directory changed during cleanup",
            ));
        }
        map_fs(fs::unlinkat(&self.file, name, AtFlags::REMOVEDIR))?;
        self.sync()
    }
}

fn readable<T>(file: rustix::io::Result<T>) -> Result<Option<T>> {
    match file {
        Err(rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => Ok(None),
        outcome => map_fs(outcome).map(Some),
    }
}

pub fn regular(stat: &fs::Stat) -> bool {
    fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::RegularFile && stat.st_nlink == 1
}

pub fn same_file(first: &fs::Stat, second: &fs::Stat) -> bool {
    first.st_dev == second.st_dev
        && first.st_ino == second.st_ino
        && first.st_size == second.st_size
        && first.st_mtime == second.st_mtime
        && first.st_mtime_nsec == second.st_mtime_nsec
        && first.st_ctime == second.st_ctime
        && first.st_ctime_nsec == second.st_ctime_nsec
}

pub fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| Error::invalid("Missing required string"))
}

pub fn required_id<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    let id = required_string(value, key)?;
    if !uuid(id) {
        return Err(Error::invalid("Invalid identifier"));
    }
    Ok(id)
}

pub fn required_number(value: &Value, key: &str) -> Result<u64> {
    value[key]
        .as_u64()
        .ok_or_else(|| Error::invalid("Missing required integer"))
}

pub fn input_contract(inputs: &Value) -> bool {
    let Some(files) = inputs["files"].as_object() else {
        return false;
    };
    inputs.as_object().is_some_and(|item| item.len() == 2)
        && crate::parameters::valid_declaration(&inputs["parameters"])
        && {
            let mut keys = BTreeSet::new();
            files.keys().all(|name| keys.insert(folded(name)))
        }
        && files.iter().all(|(name, slot)| {
            portable(name).is_ok()
                && !name.contains('/')
                && folded(name) != "parameters.json"
                && slot.as_object().is_some_and(|fields| {
                    fields.iter().all(|(key, value)| match key.as_str() {
                        "kind" => value == "file" || value == "directory",
                        "required" => value.is_boolean(),
                        "label" => value.as_str().is_some_and(|text| {
                            !text.trim().is_empty() && text.chars().count() <= 120
                        }),
                        "accept" => slot["kind"] != "directory" && file_extensions(value),
                        _ => false,
                    })
                })
        })
}

pub fn file_extensions(value: &Value) -> bool {
    let Some(extensions) = value.as_array().filter(|items| !items.is_empty()) else {
        return false;
    };
    let mut distinct = std::collections::BTreeSet::new();
    extensions.iter().all(|extension| {
        extension
            .as_str()
            .and_then(|extension| extension.strip_prefix('.'))
            .is_some_and(|extension| {
                extension
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && extension
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
                    && distinct.insert(extension)
            })
    })
}
