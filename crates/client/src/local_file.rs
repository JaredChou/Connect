//! Handle-checked local files shared by profile import and read-only diagnostics.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetDriveTypeW, GetFileInformationByHandle,
};

pub fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn normal(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

pub fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && normal(&m))
}

pub fn pin(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    let meta = f.metadata()?;
    if !meta.is_dir() || !normal(&meta) {
        return Err(invalid());
    }
    Ok(f)
}

// Keep directory handles until the read completes. Never traverse junctions,
// UNC names, mapped network drives, or parent-directory references.
pub fn pin_local(dir: &Path) -> io::Result<Vec<File>> {
    let mut parts = dir.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid());
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(invalid());
    };
    if !matches!(parts.next(), Some(Component::RootDir)) {
        return Err(invalid());
    }
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // DRIVE_REMOVABLE or DRIVE_FIXED.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err(invalid());
    }
    let mut path = PathBuf::from(prefix.as_os_str());
    path.push(r"\");
    let mut dirs = Vec::new();
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        path.push(name);
        dirs.push(pin(&path)?);
    }
    Ok(dirs)
}

// Permit concurrent appends and rotation only for diagnostic snapshots.
pub fn snapshot(path: &Path, limit: u64, log: bool) -> io::Result<Vec<u8>> {
    let mut mode = FILE_SHARE_READ;
    if log {
        mode |= FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    }
    let f = OpenOptions::new()
        .read(true)
        .share_mode(mode)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = f.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if !meta.is_file()
        || !normal(&meta)
        || meta.len() > limit
        || unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0
        || info.nNumberOfLinks != 1
    {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    f.take(meta.len()).read_to_end(&mut bytes)?;
    if !log && meta.len() != bytes.len() as u64 {
        return Err(invalid());
    }
    Ok(bytes)
}
