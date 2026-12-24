//! Extracting the archives of the processing folder: zip and cbz, rar and cbr.

use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::files::move_folder;

pub const ARCHIVE_EXTENSIONS: [&str; 4] = ["cbr", "cbz", "zip", "rar"];

/// The end of the name of a folder an archive is being extracted to.
const EXTRACTING: &str = ".extracting";

/// Whether the folder is what an extraction that was interrupted left: not a whole chapter. The archive is still there.
pub fn is_partial(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(EXTRACTING))
}

/// What failed, as the key of its message.
#[derive(Debug)]
pub struct ExtractError {
    pub key: &'static str,
    pub source: Box<dyn Error + Send + Sync>,
}

/// Extracts an archive into the folder of its name without extension, then removes it. It stays when it fails, and
/// nothing of it is in the folder: it is extracted aside, and moved there once whole.
pub fn extract_in_place(file: &Path) -> Result<(), ExtractError> {
    let is_rar = file
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rar") || extension.eq_ignore_ascii_case("cbr"));
    let destination = file.with_extension("");
    // With the extension: a zip and a rar of one name are extracted at once.
    let mut partial = file.as_os_str().to_owned();
    partial.push(EXTRACTING);
    let partial = PathBuf::from(partial);
    let extract = || -> Result<(), Box<dyn Error + Send + Sync>> {
        if partial.exists() {
            fs::remove_dir_all(&partial)?;
        }
        fs::create_dir_all(&partial)?;
        if is_rar {
            extract_rar(file, &partial)?;
        } else {
            extract_zip(file, &partial)?;
            refuse_replacing(&partial, &destination)?;
        }
        move_folder(&partial, &destination)?;
        Ok(fs::remove_file(file)?)
    };
    extract().map_err(|source| {
        if let Err(error) = fs::remove_dir_all(&partial)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not delete what was extracted of an archive");
        }
        ExtractError {
            key: if is_rar { "ExtractRar" } else { "ExtractZip" },
            source,
        }
    })
}

/// Fails when a file of `source` is in `destination` already.
fn refuse_replacing(source: &Path, destination: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            refuse_replacing(&entry.path(), &target)?;
        } else if target.exists() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
    }
    Ok(())
}

/// An entry leading out of the folder is refused, as is a second one of the same name.
fn extract_zip(file: &Path, destination: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut archive = ZipArchive::new(File::open(file)?)?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.enclosed_name().ok_or("an entry leads out of the folder")?;
        let path = destination.join(name);
        if entry.is_dir() {
            fs::create_dir_all(path)?;
            continue;
        }
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        io::copy(&mut entry, &mut File::create_new(path)?)?;
    }
    Ok(())
}

/// Files already there are replaced, as SharpCompress does. Links are left out.
fn extract_rar(file: &Path, destination: &Path) -> rars::Result<()> {
    let mut options = rars::ExtractDirOptions::default();
    options.overwrite = rars::OverwritePolicy::Always;
    options.symlinks = rars::SymlinkPolicy::Skip;
    options.restore_modes = false;
    rars::ArchiveReader::read_path(file)?.extract_to_dir(destination, &options)?;
    Ok(())
}

/// The cbz of a chapter folder: its files, sub folders included, links left out. Stored as they are: the images are
/// compressed already.
pub fn compress(folder: &Path) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut folders = vec![folder.to_path_buf()];
    while let Some(current) = folders.pop() {
        let mut entries = fs::read_dir(&current)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() {
                let name = path.strip_prefix(folder)?.to_str().ok_or("a file name is not text")?;
                archive.start_file(name.replace(std::path::MAIN_SEPARATOR, "/"), options)?;
                io::copy(&mut File::open(&path)?, &mut archive)?;
            }
        }
    }
    Ok(archive.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::extract_in_place;
    use crate::storage::TestFolder;

    #[test]
    fn a_rar_is_extracted_then_removed() {
        for extension in ["rar", "CBR"] {
            let test = TestFolder::new();
            let file = test.path().join(format!("Chapter 1.{extension}"));
            let mut archive = rars::Builder::new(rars::ArchiveVersion::Rar50);
            for (name, content) in [("1.webp", "one"), ("extra/2.webp", "two")] {
                archive.add_bytes(name.into(), content.into(), None, None).unwrap();
            }
            fs::write(&file, archive.to_bytes().unwrap()).unwrap();

            assert!(extract_in_place(&file).is_ok());

            let chapter = test.path().join("Chapter 1");
            assert_eq!(fs::read(chapter.join("1.webp")).unwrap(), b"one");
            assert_eq!(fs::read(chapter.join("extra/2.webp")).unwrap(), b"two");
            assert!(!file.exists());
        }
    }

    /// A zip replaces nothing.
    #[test]
    fn a_zip_goes_into_a_folder_already_there_unless_it_holds_one_of_its_files() {
        let test = TestFolder::new();
        let file = test.path().join("Chapter 1.zip");
        let chapter = test.path().join("Chapter 1");
        fs::create_dir(&chapter).unwrap();
        let mut archive = zip::ZipWriter::new(fs::File::create(&file).unwrap());
        for name in ["1.webp", "2.webp"] {
            archive
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(b"new").unwrap();
        }
        archive.finish().unwrap();

        fs::write(chapter.join("2.webp"), "old").unwrap();
        assert_eq!(extract_in_place(&file).unwrap_err().key, "ExtractZip");
        assert_eq!(fs::read(chapter.join("2.webp")).unwrap(), b"old");
        assert!(!chapter.join("1.webp").exists());
        assert!(file.is_file());

        fs::rename(chapter.join("2.webp"), chapter.join("0.webp")).unwrap();
        extract_in_place(&file).unwrap();
        assert_eq!(fs::read_dir(&chapter).unwrap().count(), 3);
        // The archive and what it was extracted to aside are gone.
        assert_eq!(fs::read_dir(test.path()).unwrap().count(), 1);
    }

    #[test]
    fn what_is_not_an_archive_is_kept_and_told_by_its_kind() {
        let test = TestFolder::new();
        for (name, key) in [("a.rar", "ExtractRar"), ("b.zip", "ExtractZip")] {
            let file = test.path().join(name);
            fs::write(&file, "not an archive").unwrap();
            assert_eq!(extract_in_place(&file).unwrap_err().key, key);
            assert!(file.is_file());
        }
    }

    #[test]
    fn an_entry_leading_out_of_the_folder_is_refused() {
        for name in ["../out.webp", "extra/../../out.webp"] {
            let test = TestFolder::new();
            let file = test.path().join("Chapter 1.zip");
            let mut archive = zip::ZipWriter::new(fs::File::create(&file).unwrap());
            archive
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(b"out").unwrap();
            archive.finish().unwrap();

            assert_eq!(extract_in_place(&file).unwrap_err().key, "ExtractZip", "{name}");
            assert!(!test.path().join("out.webp").exists(), "{name}");
            assert!(file.is_file());
        }
    }
}
