//! Archives as read-only folders: the paths inside them ([`ArchivePath`]) and a file system over
//! them ([`ArchiveFs`]).
//!
//! A path inside an archive is written `archive://<archive file>::<entry path>`, for example
//! `archive://C:/Downloads/files.zip::docs/readme.txt`. The archive file's path keeps its `/`
//! separators and the entry path inside it is `/`-separated and empty at the archive's root.
//! `::` can't be part of a Windows file name, so the split is unambiguous. Like remote locations
//! ([`crate::remote`]), such a path travels through Arke as an ordinary `PathBuf`; [`ArchiveFs`]
//! answers for it and passes every other path on to the file system it wraps.
//!
//! Archives are read-only here: listing, stat and reading entries work; watching, links and
//! writing answer "not supported", the way remote locations do for watching.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::archive::{self, ArchiveError, ArchiveKind, ArchiveListing};
use crate::entry::{Entry, EntryKind};
use crate::fs::{DirIter, Fs, SizeItem, scan_sizes_by_listing};

/// The scheme every archive path starts with.
const SCHEME: &str = "archive://";

/// Whether `path` is an archive location (cheap prefix check, no I/O).
pub fn is_archive(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.get(..SCHEME.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(SCHEME))
    })
}

/// A parsed path inside an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchivePath {
    /// The archive file. Local only: an archive on a server is not browsed as a folder (yet).
    pub archive: PathBuf,
    /// What kind of archive it is (from its name).
    pub kind: ArchiveKind,
    /// `/`-separated path inside the archive; empty at its root.
    pub inner: String,
}

/// `/`-separated, without empty or `.` segments; `..` steps back up, never out of the archive.
fn clean_inner(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The entry name as the archive browser shows it: `/`-separated, without empty or `.`
/// segments; `None` for an entry that would leave the archive (`..`).
pub(crate) fn clean_listing_path(raw: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

impl ArchivePath {
    /// Parses an archive location; `None` if `path` isn't one or names no known archive kind.
    pub fn parse(path: &Path) -> Option<Self> {
        if !is_archive(path) {
            return None;
        }
        let text = path.to_str()?;
        let rest = &text[SCHEME.len()..];
        let (archive_text, inner_text) = rest.split_once("::")?;
        let archive_text = archive_text.trim_end_matches(['/', '\\']);
        if archive_text.is_empty() {
            return None;
        }
        let archive = PathBuf::from(archive_text);
        let name = archive.file_name()?.to_str()?;
        let kind = archive::archive_kind(name)?;
        let inner = clean_inner(inner_text);
        Some(Self {
            archive,
            kind,
            inner,
        })
    }

    /// Canonical form of the path (`/` separators in the archive file's path too).
    #[must_use]
    pub fn to_path(&self) -> PathBuf {
        let archive = self.archive.to_string_lossy();
        let archive = if cfg!(windows) {
            archive.replace('\\', "/")
        } else {
            archive.into_owned()
        };
        PathBuf::from(format!("{SCHEME}{archive}::{}", self.inner))
    }

    /// The location of `name` directly in this folder.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        let inner = if self.inner.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.inner)
        };
        Self {
            archive: self.archive.clone(),
            kind: self.kind,
            inner,
        }
        .to_path()
    }

    /// The folder holding this location: the archive's own folder at the archive's root, the
    /// parent folder inside the archive otherwise. `None` at a drive root's archive.
    #[must_use]
    pub fn parent(&self) -> Option<PathBuf> {
        if self.inner.is_empty() {
            return crate::path::parent(&self.archive)
                .map(|parent| crate::path::normalize(&parent));
        }
        let inner = match self.inner.rsplit_once('/') {
            Some((head, _)) => head.to_owned(),
            None => String::new(),
        };
        Some(
            Self {
                archive: self.archive.clone(),
                kind: self.kind,
                inner,
            }
            .to_path(),
        )
    }

    /// The name shown for this location: the archive file's name at the root, the entry's name
    /// inside.
    #[must_use]
    pub fn leaf_name(&self) -> Option<String> {
        if self.inner.is_empty() {
            return self
                .archive
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
        }
        self.inner.rsplit('/').next().map(str::to_owned)
    }

    /// The path bar's segments: the archive's folder, the archive itself, then each folder inside.
    #[must_use]
    pub fn breadcrumbs(&self) -> Vec<(String, PathBuf)> {
        let mut out = crate::path::parent(&self.archive)
            .map_or_default(|parent| crate::path::breadcrumbs(&parent));
        let archive_name = self.archive.file_name().map_or_else(
            || self.archive.to_string_lossy().into_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        out.push((
            archive_name,
            Self {
                archive: self.archive.clone(),
                kind: self.kind,
                inner: String::new(),
            }
            .to_path(),
        ));
        let mut acc = String::new();
        for part in self.inner.split('/').filter(|p| !p.is_empty()) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            out.push((
                part.to_owned(),
                Self {
                    archive: self.archive.clone(),
                    kind: self.kind,
                    inner: acc.clone(),
                }
                .to_path(),
            ));
        }
        out
    }
}

/// The root location of the archive file `archive`, if its name says it is one Arke can read.
#[must_use]
pub fn root_of(archive: &Path) -> Option<PathBuf> {
    // An archive inside an archive stays a plain file for now: it opens outside Arke, or is
    // previewed from its bytes; neither archive is browsed as folders of its own here.
    if is_archive(archive) {
        return None;
    }
    let name = archive.file_name()?.to_str()?;
    let kind = archive::archive_kind(name)?;
    if crate::remote::is_remote(archive) {
        return None;
    }
    Some(
        ArchivePath {
            archive: archive.to_path_buf(),
            kind,
            inner: String::new(),
        }
        .to_path(),
    )
}

/// The archive file an archive location belongs to.
#[must_use]
pub fn archive_of(path: &Path) -> Option<PathBuf> {
    ArchivePath::parse(path).map(|ap| ap.archive)
}

/// One item directly in an archive folder.
struct Child {
    name: String,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
}

/// The items directly under `dir` (an `ArchivePath::inner`), from the archive's flat listing.
/// Folders that only appear in the paths of the entries under them are added too.
fn children(listing: &ArchiveListing, dir: &str) -> Vec<Child> {
    let mut out: Vec<Child> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for item in &listing.items {
        let Some(path) = clean_listing_path(&item.path) else {
            continue;
        };
        let rest = if dir.is_empty() {
            path.as_str()
        } else {
            let Some(rest) = path.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) else {
                continue;
            };
            rest
        };
        if rest.is_empty() {
            continue;
        }
        let (name, nested) = match rest.split_once('/') {
            Some((name, _)) => (name, true),
            None => (rest, false),
        };
        if let Some(&ix) = index.get(name) {
            let child = &mut out[ix];
            if !nested && !item.is_dir {
                child.size = item.size;
                child.modified = item.modified;
            }
            child.is_dir |= item.is_dir || nested;
            continue;
        }
        index.insert(name.to_owned(), out.len());
        out.push(Child {
            name: name.to_owned(),
            is_dir: item.is_dir || nested,
            size: if item.is_dir || nested { 0 } else { item.size },
            modified: if nested { None } else { item.modified },
        });
    }
    out
}

/// The folder an inner path sits in and the name of its last segment.
fn split_inner(inner: &str) -> (&str, &str) {
    match inner.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", inner),
    }
}

fn child_entry(child: Child) -> Entry {
    let kind = if child.is_dir {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    Entry::new(child.name, kind, child.size, child.modified, 0)
}

fn to_io(error: ArchiveError) -> io::Error {
    io::Error::other(error)
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} is not available inside archives"),
    )
}

fn not_found(inner: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("no such entry in the archive: {inner}"),
    )
}

fn is_a_directory(inner: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{inner} is a folder inside the archive"),
    )
}

/// The archive file's length and date: a changed archive is listed again.
type Stamp = (u64, Option<SystemTime>);

struct Cached {
    stamp: Stamp,
    listing: Arc<ArchiveListing>,
}

/// Decodes entry names that aren't UTF-8 (the system's ANSI code page on Windows).
pub type LegacyNameDecoder = Box<dyn Fn(&[u8]) -> String + Send + Sync>;

/// Turns a zip's local wall-clock dates into moments (the platform's local clock).
pub type LocalClock = Box<dyn Fn(SystemTime) -> Option<[u16; 6]> + Send + Sync>;

/// [`Fs`] over archive locations: lists and reads the entries inside an archive as folders and
/// files, and hands everything else to the file system it wraps.
pub struct ArchiveFs {
    inner: Arc<dyn Fs>,
    /// Turns a zip's local wall-clock dates into moments (the platform's local clock).
    local_time: LocalClock,
    /// Decodes entry names that aren't UTF-8 (the system's ANSI code page on Windows).
    decode_legacy: LegacyNameDecoder,
    cache: Mutex<HashMap<PathBuf, Cached>>,
}

impl ArchiveFs {
    /// Wraps `inner`, which answers for every path that isn't inside an archive.
    pub fn new(
        inner: Arc<dyn Fs>,
        local_time: LocalClock,
        decode_legacy: LegacyNameDecoder,
    ) -> Self {
        Self {
            inner,
            local_time,
            decode_legacy,
            cache: Mutex::default(),
        }
    }

    /// The archive's listing, cached while the archive file itself is unchanged.
    fn listing(&self, ap: &ArchivePath) -> io::Result<Arc<ArchiveListing>> {
        let meta = fs::metadata(&ap.archive)?;
        let stamp: Stamp = (meta.len(), meta.modified().ok());
        if let Some(hit) = self.cache.lock().get(&ap.archive)
            && hit.stamp == stamp
        {
            return Ok(Arc::clone(&hit.listing));
        }
        let listing = archive::list_path_with_times(
            ap.kind,
            &ap.archive,
            usize::MAX,
            &*self.decode_legacy,
            &*self.local_time,
        )
        .map_err(to_io)?;
        let listing = Arc::new(listing);
        self.cache.lock().insert(
            ap.archive.clone(),
            Cached {
                stamp,
                listing: Arc::clone(&listing),
            },
        );
        Ok(listing)
    }

    /// The entry `ap` names (not the archive root).
    fn entry_of(&self, ap: &ArchivePath) -> io::Result<Child> {
        let listing = self.listing(ap)?;
        let (dir, name) = split_inner(&ap.inner);
        children(&listing, dir)
            .into_iter()
            .find(|child| child.name == name)
            .ok_or_else(|| not_found(&ap.inner))
    }
}

impl Fs for ArchiveFs {
    fn read_dir(&self, path: &Path) -> io::Result<DirIter> {
        let Some(ap) = ArchivePath::parse(path) else {
            return self.inner.read_dir(path);
        };
        let listing = self.listing(&ap)?;
        let entries: Vec<io::Result<Entry>> = children(&listing, &ap.inner)
            .into_iter()
            .map(|child| Ok(child_entry(child)))
            .collect();
        Ok(Box::new(entries.into_iter()))
    }

    fn stat(&self, path: &Path) -> io::Result<Entry> {
        let Some(ap) = ArchivePath::parse(path) else {
            return self.inner.stat(path);
        };
        if ap.inner.is_empty() {
            let meta = fs::metadata(&ap.archive)?;
            let name = ap
                .archive
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            return Ok(Entry::new(name, EntryKind::Dir, 0, meta.modified().ok(), 0));
        }
        self.entry_of(&ap).map(child_entry)
    }

    /// Entries carry the names the archive stores; only real folders can be found under another
    /// spelling.
    fn listed_name(&self, path: &Path) -> Option<String> {
        if is_archive(path) {
            return None;
        }
        self.inner.listed_name(path)
    }

    /// Archive entry names match as written (compared as the listing shows them).
    fn folds_case(&self, folder: &Path) -> bool {
        ArchivePath::parse(folder).is_some() || self.inner.folds_case(folder)
    }

    fn watch(&self, path: &Path, on_event: crate::fs::WatchCallback) -> io::Result<Box<dyn Send>> {
        if is_archive(path) {
            return Err(unsupported("watching"));
        }
        self.inner.watch(path, on_event)
    }

    fn watch_changes(
        &self,
        path: &Path,
        on_change: crate::fs::ChangeCallback,
    ) -> io::Result<Box<dyn Send>> {
        if is_archive(path) {
            return Err(unsupported("watching"));
        }
        self.inner.watch_changes(path, on_change)
    }

    fn watch_tree(
        &self,
        path: &Path,
        on_event: crate::fs::WatchCallback,
    ) -> io::Result<Box<dyn Send>> {
        if is_archive(path) {
            return Err(unsupported("watching"));
        }
        self.inner.watch_tree(path, on_event)
    }

    fn read(&self, path: &Path, max_len: u64) -> io::Result<Vec<u8>> {
        let Some(ap) = ArchivePath::parse(path) else {
            return self.inner.read(path, max_len);
        };
        if ap.inner.is_empty() {
            return Err(is_a_directory(&ap.inner));
        }
        let entry = self.entry_of(&ap)?;
        if entry.is_dir {
            return Err(is_a_directory(&ap.inner));
        }
        if entry.size > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is larger than {max_len} bytes", ap.inner),
            ));
        }
        archive::read_entry(
            ap.kind,
            &ap.archive,
            &ap.inner,
            None,
            max_len,
            &*self.decode_legacy,
        )
        .map_err(to_io)
    }

    fn read_head(&self, path: &Path, len: u64) -> io::Result<Vec<u8>> {
        let Some(ap) = ArchivePath::parse(path) else {
            return self.inner.read_head(path, len);
        };
        if ap.inner.is_empty() {
            return Err(is_a_directory(&ap.inner));
        }
        let entry = self.entry_of(&ap)?;
        if entry.is_dir {
            return Err(is_a_directory(&ap.inner));
        }
        archive::read_entry(
            ap.kind,
            &ap.archive,
            &ap.inner,
            None,
            len,
            &*self.decode_legacy,
        )
        .map_err(to_io)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        if is_archive(path) {
            return Err(unsupported("reading links"));
        }
        self.inner.read_link(path)
    }

    fn scan_sizes(&self, dir: &Path, each: &mut dyn FnMut(SizeItem)) -> io::Result<()> {
        if is_archive(dir) {
            return scan_sizes_by_listing(self, dir, each);
        }
        self.inner.scan_sizes(dir, each)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_archive_path_round_trips() {
        let ap = ArchivePath::parse(Path::new("archive://C:/x/a.zip::dir/sub/f.txt")).unwrap();
        assert_eq!(ap.kind, ArchiveKind::Zip);
        assert_eq!(ap.inner, "dir/sub/f.txt");
        assert_eq!(
            ap.to_path(),
            PathBuf::from("archive://C:/x/a.zip::dir/sub/f.txt")
        );
        // `Path::join` adds a backslash on Windows.
        let joined = ap.to_path().join("g.txt");
        assert_eq!(
            ArchivePath::parse(&joined).unwrap().inner,
            "dir/sub/f.txt/g.txt"
        );
        let root = ArchivePath::parse(Path::new("archive://C:/x/a.zip::")).unwrap();
        assert_eq!(root.inner, "");
        assert_eq!(root.leaf_name().as_deref(), Some("a.zip"));
        assert_eq!(root.parent(), Some(PathBuf::from("C:/x")));
        assert_eq!(
            ap.parent(),
            Some(PathBuf::from("archive://C:/x/a.zip::dir/sub"))
        );
    }

    #[test]
    fn names_that_climb_out_are_closed() {
        assert_eq!(clean_inner("a/./b//c"), "a/b/c");
        assert_eq!(clean_inner("a/../b"), "b");
        assert!(clean_listing_path("../evil").is_none());
        assert!(ArchivePath::parse(Path::new("archive://C:/x/a.txt::")).is_none());
        assert!(ArchivePath::parse(Path::new("C:/x/a.zip")).is_none());
    }

    #[test]
    fn children_fold_implied_folders_and_skip_deep_items() {
        let item = |path: &str, size: u64, is_dir: bool| archive::ArchiveItem {
            path: path.to_owned(),
            size,
            is_dir,
            modified: None,
        };
        let listing = ArchiveListing {
            items: vec![
                item("./", 0, true),
                item("./docs/a.txt", 5, false),
                item("./docs/sub/b.txt", 7, false),
                item("./top.txt", 3, false),
            ],
            ..ArchiveListing::default()
        };
        let root: Vec<(String, bool, u64)> = children(&listing, "")
            .into_iter()
            .map(|c| (c.name, c.is_dir, c.size))
            .collect();
        assert_eq!(
            root,
            vec![
                ("docs".to_owned(), true, 0),
                ("top.txt".to_owned(), false, 3)
            ]
        );
        let docs: Vec<(String, bool, u64)> = children(&listing, "docs")
            .into_iter()
            .map(|c| (c.name, c.is_dir, c.size))
            .collect();
        assert_eq!(
            docs,
            vec![("a.txt".to_owned(), false, 5), ("sub".to_owned(), true, 0)]
        );
    }

    fn write_test_zip(path: &Path) {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_directory("docs/", opts).unwrap();
        zip.start_file("docs/readme.txt", opts).unwrap();
        zip.write_all(b"hello").unwrap();
        zip.start_file("top.txt", opts).unwrap();
        zip.write_all(b"xy").unwrap();
        zip.finish().unwrap();
    }

    fn archive_fs() -> ArchiveFs {
        ArchiveFs::new(
            Arc::new(crate::fs::RealFs),
            Box::new(|_| Some([2024, 1, 2, 3, 4, 5])),
            Box::new(|b| String::from_utf8_lossy(b).into_owned()),
        )
    }

    #[test]
    fn lists_and_reads_inside_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("a.zip");
        write_test_zip(&zip);
        let fs_impl = archive_fs();
        let root = root_of(&zip).unwrap();

        // The archive root is a folder named like the archive.
        let stat = fs_impl.stat(&root).unwrap();
        assert_eq!(&*stat.name, "a.zip");
        assert_eq!(stat.kind, EntryKind::Dir);

        // Its entries are the archive's top level, folders included.
        let mut names: Vec<String> = fs_impl
            .read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().name.to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["docs", "top.txt"]);

        let docs = ArchivePath::parse(&root).unwrap().join("docs");
        let mut docs_names: Vec<String> = fs_impl
            .read_dir(&docs)
            .unwrap()
            .map(|e| e.unwrap().name.to_string())
            .collect();
        docs_names.sort();
        assert_eq!(docs_names, ["readme.txt"]);

        // A file inside reads like a file.
        let readme = ArchivePath::parse(&root)
            .unwrap()
            .join("docs")
            .join("readme.txt");
        assert_eq!(fs_impl.stat(&readme).unwrap().kind, EntryKind::File);
        assert_eq!(fs_impl.stat(&readme).unwrap().size, 5);
        assert_eq!(fs_impl.read(&readme, 100).unwrap(), b"hello");
        assert_eq!(fs_impl.read_head(&readme, 2).unwrap(), b"he");
        // Too small a limit for the whole file is an error; a folder is not readable.
        assert!(fs_impl.read(&readme, 2).is_err());
        assert!(fs_impl.read(&root, 100).is_err());
        assert!(fs_impl.stat(&docs.join("nope.txt")).is_err());

        // Going up from the archive root leaves the archive next to the file.
        assert_eq!(
            ArchivePath::parse(&root).unwrap().parent(),
            Some(dir.path().to_path_buf())
        );
        // Watching isn't available inside an archive, and the pane copes (it relists on F5).
        assert!(fs_impl.watch(&root, Box::new(|_| {})).is_err());

        // Non-archive paths still go to the file system underneath.
        assert_eq!(&fs_impl.read_head(&zip, 4).unwrap(), b"PK\x03\x04");
    }
}
