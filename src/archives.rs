//! Extracting the archives of the processing folder: zip and cbz, rar and cbr.

use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::Path;

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const ARCHIVE_EXTENSIONS: [&str; 4] = ["cbr", "cbz", "zip", "rar"];

/// What failed, as the key of its message.
pub struct ExtractError {
    pub key: &'static str,
    pub source: Box<dyn Error + Send + Sync>,
}

/// Extracts an archive into the folder of its name without extension, then removes it. It stays when it fails.
pub fn extract_in_place(file: &Path) -> Result<(), ExtractError> {
    let is_rar = file
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rar") || extension.eq_ignore_ascii_case("cbr"));
    let destination = file.with_extension("");
    let extract = || -> Result<(), Box<dyn Error + Send + Sync>> {
        fs::create_dir_all(&destination)?;
        if is_rar {
            extract_rar(file, &destination)?;
        } else {
            extract_zip(file, &destination)?;
        }
        Ok(fs::remove_file(file)?)
    };
    extract().map_err(|source| ExtractError {
        key: if is_rar { "ExtractRar" } else { "ExtractZip" },
        source,
    })
}

/// A file already there is not replaced, and an entry leading out of the folder is refused, as C#'s `ZipFile`.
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
