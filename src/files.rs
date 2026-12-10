//! Moving files and folders, also to another volume, which a rename cannot do.

use std::io;
use std::path::Path;

/// Moves a file, replacing the destination.
pub fn move_file(source: &Path, destination: &Path) -> io::Result<()> {
    match std::fs::rename(source, destination) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => copy_then_remove(source, destination),
        result => result,
    }
}

/// Copied beside the destination first: a failed copy leaves neither a half file nor loses the one replaced.
fn copy_then_remove(source: &Path, destination: &Path) -> io::Result<()> {
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".part");
    let copied = std::fs::copy(source, &partial).and_then(|_| std::fs::rename(&partial, destination));
    if copied.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    copied?;
    std::fs::remove_file(source)
}

/// Moves a folder, merged into the destination when it exists: files of the same name are replaced.
pub fn move_folder(source: &Path, destination: &Path) -> io::Result<()> {
    if !destination.is_dir() {
        match std::fs::rename(source, destination) {
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {}
            result => return result,
        }
    }
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let path = entry?.path();
        let Some(name) = path.file_name() else { continue };
        let target = destination.join(name);
        if path.is_dir() {
            move_folder(&path, &target)?;
        } else {
            move_file(&path, &target)?;
        }
    }
    // A linked folder is a file to remove.
    if source.is_symlink() {
        std::fs::remove_file(source)
    } else {
        std::fs::remove_dir(source)
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::TestFolder;
    use std::fs;

    use super::{copy_then_remove, move_folder};

    #[test]
    fn a_folder_is_merged_into_an_existing_one() {
        let folder = TestFolder::new();
        let (source, destination) = (folder.path().join("a"), folder.path().join("b"));
        fs::create_dir_all(source.join("chapter")).unwrap();
        fs::create_dir_all(destination.join("chapter")).unwrap();
        fs::write(source.join("chapter/1"), "new").unwrap();
        fs::write(destination.join("chapter/1"), "old").unwrap();
        fs::write(destination.join("chapter/2"), "kept").unwrap();

        move_folder(&source, &destination).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read_to_string(destination.join("chapter/1")).unwrap(), "new");
        assert_eq!(fs::read_to_string(destination.join("chapter/2")).unwrap(), "kept");
    }

    #[test]
    fn copying_replaces_the_destination_and_removes_the_source() {
        let folder = TestFolder::new();
        let (source, destination) = (folder.path().join("a"), folder.path().join("b"));
        fs::write(&source, "new").unwrap();
        fs::write(&destination, "old").unwrap();

        copy_then_remove(&source, &destination).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "new");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
    }
}
