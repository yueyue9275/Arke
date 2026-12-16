//! Real files for what an archive holds. An archive is browsed as folders (`arke_core::archive_vfs`),
//! but everything that leaves Arke for the system — a program opening a file, the thumbnail host
//! drawing a PDF or a video's frame, the property system reading a media file — takes a path to a
//! file of its own, and an entry inside an archive is not one. Each entry is copied out to a cache
//! folder under the temp folder first, and that copy is what the system is handed, the way a file on
//! a server is downloaded before it opens.

use std::path::{Path, PathBuf};

use arke_core::archive_vfs::ArchivePath;
use arke_core::{Fs, archive};

/// Largest entry copied out of an archive to make a thumbnail of it: a bigger one keeps its type's
/// icon, as a video too big to thumbnail keeps its own in a folder.
pub(crate) const MAX_THUMBNAIL_COPY: u64 = 32 << 20;

/// Largest entry copied out of an archive to show it in the preview pane (a PDF's page, a video's
/// frame, an audio file's details).
pub(crate) const MAX_PREVIEW_COPY: u64 = 256 << 20;

/// An entry as the archive lists it: its size and modified time. A copy in the cache folder is that
/// entry as it was, so an archive replaced by another of the same name gets copies of its own.
type Stamp = (u64, Option<std::time::SystemTime>);

/// Where a file inside an archive is copied to when it is opened, previewed or thumbnailed: a folder
/// of its own under the temp folder, named by a hash of the location in the archive and of the entry
/// as listed, so two files of the same name from different folders never meet, and neither does a
/// changed entry meet the copy of it that was.
pub(crate) fn cache_dir(ap: &ArchivePath, stamp: Stamp) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ap.to_path().to_string_lossy().hash(&mut hasher);
    stamp.hash(&mut hasher);
    std::env::temp_dir()
        .join("Arke")
        .join("archive")
        .join(format!("{:016x}", hasher.finish()))
}

/// The entry `ap` names as the file system lists it (`(0, None)` when it can't be, which is an entry
/// extraction finds missing anyway).
fn stamp_of(fs: &dyn Fs, ap: &ArchivePath) -> Stamp {
    fs.stat(&ap.to_path())
        .map_or((0, None), |entry| (entry.size, entry.modified))
}

/// The copy an entry already has in the cache folder, if any (the archive was read for it before).
fn copied(ap: &ArchivePath, stamp: Stamp) -> Option<PathBuf> {
    let file = cache_dir(ap, stamp).join(ap.inner.rsplit('/').next().unwrap_or_default());
    file.exists().then_some(file)
}

/// Copies the entry `ap` names into its cache folder and returns the real file's path. A copy made
/// before is reused (it is that same entry); `decode` reads entry names that aren't UTF-8. Reads the
/// archive: background thread.
pub(crate) fn copy_out(
    fs: &dyn Fs,
    decode: &dyn Fn(&[u8]) -> String,
    ap: &ArchivePath,
) -> Result<PathBuf, String> {
    let stamp = stamp_of(fs, ap);
    if let Some(file) = copied(ap, stamp) {
        return Ok(file);
    }
    let dir = cache_dir(ap, stamp);
    archive::extract_entry(ap.kind, &ap.archive, &ap.inner, &dir, None, decode)
        .map_err(|error| error.to_string())?;
    Ok(dir.join(ap.inner.rsplit('/').next().unwrap_or_default()))
}

/// The real file to hand the system for `path`, which outside archives is a file of its own: the file
/// itself, or an archive entry's copy in the cache folder ([`copy_out`]). `None` for an archive
/// location that has no file of its own — the archive's root folder, an entry over `max` bytes (a
/// thumbnail of it is not worth the copy), or an archive on a server, which would be downloaded
/// whole. Reads the archive: background thread.
pub(crate) fn real_path(
    fs: &dyn Fs,
    decode: &dyn Fn(&[u8]) -> String,
    path: &Path,
    max: u64,
) -> Option<PathBuf> {
    let Some(ap) = ArchivePath::parse(path) else {
        return Some(path.to_path_buf());
    };
    if ap.inner.is_empty() || arke_core::remote::is_remote(&ap.archive) {
        return None;
    }
    let stamp = stamp_of(fs, &ap);
    if let Some(file) = copied(&ap, stamp) {
        return Some(file);
    }
    // The size the archive lists for it, before anything is read out of it.
    if stamp.0 > max {
        return None;
    }
    copy_out(fs, decode, &ap).ok()
}

/// [`real_path`] for a thumbnail, at [`MAX_THUMBNAIL_COPY`].
pub(crate) fn thumbnail_path(
    fs: &dyn Fs,
    decode: &dyn Fn(&[u8]) -> String,
    path: &Path,
) -> Option<PathBuf> {
    real_path(fs, decode, path, MAX_THUMBNAIL_COPY)
}

/// [`real_path`] for the preview pane, at [`MAX_PREVIEW_COPY`].
pub(crate) fn preview_path(
    fs: &dyn Fs,
    decode: &dyn Fn(&[u8]) -> String,
    path: &Path,
) -> Option<PathBuf> {
    real_path(fs, decode, path, MAX_PREVIEW_COPY)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// A zip holding `docs/text.txt` and a megabyte file, at the path returned.
    fn a_zip(dir: &Path) -> PathBuf {
        let path = dir.join("a.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("docs/text.txt", options).unwrap();
        zip.write_all(b"hello").unwrap();
        zip.start_file("docs/big.bin", options).unwrap();
        zip.write_all(&vec![0u8; 1 << 20]).unwrap();
        zip.finish().unwrap();
        path
    }

    /// ASCII names only: nothing to decode.
    fn no_decoding(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn archive_location(zip: &Path, inner: &str) -> ArchivePath {
        ArchivePath::parse(
            &ArchivePath {
                archive: zip.to_path_buf(),
                kind: archive::ArchiveKind::Zip,
                inner: inner.to_owned(),
            }
            .to_path(),
        )
        .unwrap()
    }

    /// The file system archives are read through, with no platform clock or code page: the names
    /// here are ASCII and the times are the archive's own.
    fn archive_fs() -> arke_core::archive_vfs::ArchiveFs {
        arke_core::archive_vfs::ArchiveFs::new(
            std::sync::Arc::new(arke_core::RealFs),
            Box::new(|_| None),
            Box::new(|bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned()),
        )
    }

    #[test]
    fn an_entry_is_copied_out_to_a_file_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let zip = a_zip(dir.path());
        let fs = archive_fs();
        let ap = archive_location(&zip, "docs/text.txt");
        let file = copy_out(&fs, &no_decoding, &ap).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"hello");
        assert!(file.starts_with(std::env::temp_dir()));
        // Copied before: the same file, without reading the archive again.
        assert_eq!(copy_out(&fs, &no_decoding, &ap).unwrap(), file);
    }

    #[test]
    fn a_changed_archive_gets_a_copy_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let zip = a_zip(dir.path());
        let fs = archive_fs();
        let ap = archive_location(&zip, "docs/text.txt");
        let first = copy_out(&fs, &no_decoding, &ap).unwrap();
        // Another archive of the same name, with another text in that entry.
        std::fs::remove_file(&zip).unwrap();
        {
            let mut zip_file = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
            zip_file
                .start_file("docs/text.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip_file.write_all(b"goodbye").unwrap();
            zip_file.finish().unwrap();
        }
        let second = copy_out(&fs, &no_decoding, &ap).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(second).unwrap(), b"goodbye");
    }

    #[test]
    fn a_root_folder_has_no_file_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let zip = a_zip(dir.path());
        let root = arke_core::archive_vfs::root_of(&zip).unwrap();
        let fs = archive_fs();
        assert!(real_path(&fs, &no_decoding, &root, MAX_PREVIEW_COPY).is_none());
        // A file outside an archive is itself.
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, b"x").unwrap();
        assert_eq!(
            real_path(&fs, &no_decoding, &plain, MAX_PREVIEW_COPY),
            Some(plain)
        );
    }

    #[test]
    fn an_entry_over_the_limit_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let zip = a_zip(dir.path());
        let fs = archive_fs();
        let big = archive_location(&zip, "docs/big.bin");
        assert!(real_path(&fs, &no_decoding, &big.to_path(), 4096).is_none());
        assert!(real_path(&fs, &no_decoding, &big.to_path(), MAX_THUMBNAIL_COPY).is_some());
    }
}
