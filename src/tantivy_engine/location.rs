//! Where the index lives: `.anything` at the root of one volume, one directory per indexed volume.
//!
//! The setting is a volume, not a path. An index is read on every keystroke and written once per
//! volume, so on a machine with one fast disk and one slow one it belongs on the fast one, and on a
//! machine whose volumes are nearly full it belongs on the empty one. The folder inside that volume
//! is not a choice: it is always `X:\.anything`, so there is one place to look, one place to move
//! and nothing to type. `X:\.anything\C` holds the index of `C:`, and so on — each volume's
//! directory is self-contained, which is what lets [`migrate`] move a whole index to another volume
//! as a single directory rename (or a copy and delete across volumes).
//!
//! When volumes have no letters to name them — anything that is not Windows, where `/` is not
//! writable for a user program — the index goes to the app's data directory instead.

use crate::index::data_dir;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The folder at the root of the chosen volume: `X:\.anything`.
pub const ROOT_DIR_NAME: &str = ".anything";

/// The folder under the app's data directory, used when volumes have no letters.
pub const CACHE_DIR_NAME: &str = "index-tantivy";

/// The directory of the index on `drive`: `X:\.anything`.
pub fn root_for(drive: char) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("{drive}:\\{ROOT_DIR_NAME}"))
    } else {
        default_root()
    }
}

/// Where the index goes when no volume can be named by a letter.
pub fn default_root() -> PathBuf {
    data_dir().join(CACHE_DIR_NAME)
}

/// The volume to put the index on when the setting names none: the fixed volume with the most free
/// space, which is the one that can hold it.
///
/// Outside Windows there are no letters to choose between: the one volume is the file system root,
/// and [`root_for`] puts the index with the app whatever letter says so.
pub fn recommended_drive() -> Option<char> {
    if cfg!(windows) {
        roomiest_volume()
    } else {
        crate::indexer::fixed_drives().first().map(|drive| drive.letter)
    }
}

/// The volume the index actually goes on: the setting when it names one, else
/// [`recommended_drive`]. A chosen volume is kept even when it has little room left — the setting
/// is the user's, and the settings window shows the free space rather than overruling them.
pub fn drive_in_use(configured: Option<char>) -> Option<char> {
    configured.or_else(recommended_drive)
}

/// The root directory of the indexes in effect.
pub fn resolve(configured: Option<char>) -> PathBuf {
    match drive_in_use(configured) {
        Some(drive) => root_for(drive),
        None => default_root(),
    }
}

/// The directory of one volume's index: `<root>/C`, `<root>/D`, …
pub fn volume_dir(root: &Path, letter: char) -> PathBuf {
    // Outside Windows the one volume's letter is `/`, which is not a name a folder can have: joining
    // it would reset the path to the file system root rather than add a directory below it.
    if letter.is_ascii_alphanumeric() {
        root.join(letter.to_string())
    } else {
        root.join("root")
    }
}

/// Deletes every volume directory under `root` and returns their names, which is how the indexes are
/// thrown away and rebuilt. A missing `root` deletes nothing, and anything that is not one of our
/// volume directories is left where it is.
pub fn clear(root: &Path) -> io::Result<Vec<String>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut removed = Vec::new();
    for (name, path) in volume_dirs(root)? {
        fs::remove_dir_all(&path)?;
        removed.push(name);
    }
    Ok(removed)
}

/// Moves every volume directory in `from` into `to` and returns the volumes that moved.
///
/// A volume directory already present in `to` is left alone: two indexes of the same volume cannot
/// be merged, and the one already in place is the one that was written later. A missing `from` is
/// an empty move, not an error, so the setting can name a root that does not exist yet.
pub fn migrate(from: &Path, to: &Path) -> io::Result<Vec<String>> {
    if !from.exists() || same_dir(from, to) {
        return Ok(Vec::new());
    }
    fs::create_dir_all(to)?;
    let mut moved = Vec::new();
    for (name, path) in volume_dirs(from)? {
        let target = to.join(&name);
        if target.exists() {
            continue;
        }
        move_dir(&path, &target)?;
        moved.push(name);
    }
    Ok(moved)
}

/// The directories of ours in `dir`, with their names: one capital letter, and a directory.
fn volume_dirs(dir: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut chars = name.chars();
        let is_volume = matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_uppercase());
        if is_volume && entry.file_type()?.is_dir() {
            found.push((name, entry.path()));
        }
    }
    Ok(found)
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
        // `/` is the one-volume letter outside Windows and a path, not a name: joining it would
        // reset the root instead of adding a directory under it.
        assert_eq!(volume_dir(&root, '/'), root.join("root"));
    }

    /// The setting is a volume, so the folder inside it is fixed — that is the whole point of not
    /// letting a path be typed in.
    #[cfg(windows)]
    #[test]
    fn the_index_goes_in_dot_anything_on_the_chosen_volume() {
        assert_eq!(root_for('E'), PathBuf::from(r"E:\.anything"));
        assert_eq!(root_for('C'), PathBuf::from(r"C:\.anything"));
        assert_eq!(resolve(Some('D')), PathBuf::from(r"D:\.anything"));
    }

    #[test]
    fn a_chosen_volume_is_kept_and_nothing_chosen_means_the_emptiest() {
        assert_eq!(drive_in_use(Some('D')), Some('D'));
        assert_eq!(drive_in_use(None), recommended_drive());
        // Whatever is in effect is a root that ends in our own folder.
        assert!(resolve(Some('D')).ends_with(ROOT_DIR_NAME) || !cfg!(windows));
    }

    #[test]
    fn clearing_removes_our_volume_directories_and_nothing_else() {
        let root = temp_dir("clear");
        for letter in ["C", "E"] {
            let dir = root.join(letter);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("meta.json"), b"{}").unwrap();
        }
        // A folder that is not a volume directory stays, and so does the root itself.
        fs::create_dir_all(root.join("notes")).unwrap();

        let mut removed = clear(&root).unwrap();
        removed.sort();
        assert_eq!(removed, ["C", "E"]);
        assert!(!root.join("E").exists());
        assert!(root.join("notes").exists(), "a folder that is not a volume stays");
        assert!(root.exists(), "the root is the setting's, not ours to delete");
    }

    #[test]
    fn clearing_nowhere_is_not_an_error() {
        let root = temp_dir("clear2");
        assert!(clear(&root.join("gone")).unwrap().is_empty());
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