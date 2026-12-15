//! Where the index lives: one root directory, one subdirectory per volume.
//!
//! The root is a setting, not a constant, because the index is written once per volume and read on
//! every keystroke: on a machine with one fast disk and one slow one it belongs on the fast one, and
//! on a machine whose volumes are nearly full it belongs on the empty one. By default it is a
//! `.anything` folder at the root of the fixed volume with the most free space
//! (`X:\.anything\C`, `X:\.anything\E`, …), falling back to the app's cache directory when no
//! volume can be asked (anything that is not Windows: `/` is not writable).
//!
//! [`migrate`] moves an existing root to another volume, which is how the setting can follow the
//! free space later: each volume's directory is self-contained, so a move is a directory rename
//! (or a copy and delete across volumes).

use crate::index::data_dir;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The folder at the root of the chosen volume: `X:\.anything`.
pub const ROOT_DIR_NAME: &str = ".anything";

/// The folder under the app's cache directory, used when no volume can be asked for space.
pub const CACHE_DIR_NAME: &str = "index-tantivy";

/// The root the app uses when the setting names none and every volume is unknown.
pub fn default_root() -> PathBuf {
    data_dir().join(CACHE_DIR_NAME)
}

/// The root to use when nothing is configured: `.anything` on the fixed volume with the most free
/// space, else [`default_root`].
pub fn recommended_root() -> PathBuf {
    match roomiest_volume() {
        Some(letter) => PathBuf::from(format!("{letter}:\\{ROOT_DIR_NAME}")),
        None => default_root(),
    }
}

/// The root in effect: `configured` when it names a directory, else [`recommended_root`]. A blank
/// or whitespace-only setting means "choose for me", which is what the settings window shows.
pub fn resolve(configured: Option<&str>) -> PathBuf {
    match configured.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => recommended_root(),
    }
}

/// The directory of one volume's index: `<root>/C`, `<root>/D`, …
pub fn volume_dir(root: &Path, letter: char) -> PathBuf {
    root.join(letter.to_string())
}

/// Moves every volume directory in `from` into `to` and returns the volumes that moved.
///
/// A volume directory already present in `to` is left alone: two indexes of the same volume cannot
/// be merged, and the one already in place is the one that was written later. A missing `from` is
/// an empty move, not an error, so the setting can name a root that does not exist yet.
pub fn migrate(from: &Path, to: &Path) -> io::Result<Vec<String>> {
    if !from.exists() {
        return Ok(Vec::new());
    }
    if same_dir(from, to) {
        return Ok(Vec::new());
    }
    fs::create_dir_all(to)?;
    let mut moved = Vec::new();
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only our own volume directories: one capital letter, nothing else.
        let mut chars = name.chars();
        let is_volume = matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_uppercase());
        if !is_volume || !entry.file_type()?.is_dir() {
            continue;
        }
        let target = to.join(&name);
        if target.exists() {
            continue;
        }
        move_dir(&entry.path(), &target)?;
        moved.push(name);
    }
    Ok(moved)
}

/// Whether two paths name the same directory, as far as that can be told without both existing.
fn same_dir(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// Moves a directory, renaming it when both ends are on one volume and copying it when they are
/// not (`fs::rename` refuses across volumes).
fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy_dir(from, to)?;
    fs::remove_dir_all(from)
}

/// Copies a directory tree. A partial copy is removed rather than left behind looking whole.
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    let result = (|| -> io::Result<()> {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_dir(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), &target)?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(to);
    }
    result
}

/// The fixed volume with the most free space, if any can be measured.
fn roomiest_volume() -> Option<char> {
    #[cfg(windows)]
    {
        let mut best: Option<(char, u64)> = None;
        for drive in crate::indexer::fixed_drives() {
            if let Some(free) = free_bytes(drive.letter)
                && best.is_none_or(|(_, most)| free > most)
            {
                best = Some((drive.letter, free));
            }
        }
        best.map(|(letter, _)| letter)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The space a volume has left, in bytes: what is available to this user, not the raw free count.
#[cfg(windows)]
pub fn free_bytes(letter: char) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    let mut available = 0u64;
    // SAFETY: `root` is a NUL-terminated UTF-16 string; the two optional out-parameters are
    // allowed to be null, and `available` is a valid `u64` for the length the call writes.
    let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(available)
}

#[cfg(not(windows))]
pub fn free_bytes(_letter: char) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "anything-location-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_volume_has_its_own_directory_under_the_root() {
        let root = PathBuf::from(r"D:\x\index");
        assert_eq!(volume_dir(&root, 'C'), root.join("C"));
        assert_eq!(volume_dir(&root, 'F'), PathBuf::from(r"D:\x\index\F"));
    }

    #[test]
    fn an_empty_setting_means_choose_one() {
        assert_eq!(resolve(None), recommended_root());
        assert_eq!(resolve(Some("   ")), recommended_root());
        assert_eq!(resolve(Some(r"D:\somewhere")), PathBuf::from(r"D:\somewhere"));
    }

    #[test]
    fn migrating_moves_every_volume_and_reports_them() {
        let from = temp_dir("from");
        let to = temp_dir("to");
        for letter in ["C", "E"] {
            let dir = from.join(letter);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("meta.json"), b"{}").unwrap();
        }
        // Something that is not ours is left where it is.
        fs::create_dir_all(from.join("notes")).unwrap();

        let mut moved = migrate(&from, &to).unwrap();
        moved.sort();
        assert_eq!(moved, ["C", "E"]);
        assert!(to.join("C").join("meta.json").exists());
        assert!(to.join("E").join("meta.json").exists());
        assert!(!from.join("C").exists(), "the source is gone once moved");
        assert!(from.join("notes").exists(), "a folder that is not a volume stays");
    }

    #[test]
    fn migrating_onto_a_volume_that_is_already_there_keeps_the_target() {
        let from = temp_dir("from2");
        let to = temp_dir("to2");
        fs::create_dir_all(from.join("C")).unwrap();
        fs::write(from.join("C").join("old"), b"old").unwrap();
        fs::create_dir_all(to.join("C")).unwrap();
        fs::write(to.join("C").join("new"), b"new").unwrap();

        assert!(migrate(&from, &to).unwrap().is_empty());
        assert!(to.join("C").join("new").exists(), "the index already in place wins");
        assert!(from.join("C").join("old").exists(), "and nothing is deleted");
    }

    #[test]
    fn migrating_from_nowhere_is_not_an_error() {
        let to = temp_dir("to3");
        let missing = to.join("gone");
        assert!(migrate(&missing, &to).unwrap().is_empty());
        assert!(migrate(&to, &to).unwrap().is_empty(), "moving onto itself does nothing");
    }
}