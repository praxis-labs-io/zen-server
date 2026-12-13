use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    GetFinalPathNameByHandleW,
};

pub fn open_folder(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = File::options().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    if final_path(&file)? != path {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub(crate) fn folder_identity(folder: File) -> io::Result<super::FolderIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(folder.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let join = |high, low| (u64::from(high) << 32) | u64::from(low);
    let file = join(info.nFileIndexHigh, info.nFileIndexLow);
    let created = join(info.ftCreationTime.dwHighDateTime, info.ftCreationTime.dwLowDateTime);
    Ok(super::FolderIdentity { id: [info.dwVolumeSerialNumber.into(), file, created], _directory: None })
}

fn final_path(file: &File) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let handle = file.as_raw_handle();
    let len = unsafe { GetFinalPathNameByHandleW(handle, null_mut(), 0, 0) };
    let mut name = vec![0; len as usize];
    let used = unsafe { GetFinalPathNameByHandleW(handle, name.as_mut_ptr(), len, 0) };
    if used == 0 || used >= len {
        return Err(io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&name[..used as usize]).into())
}

pub fn open_beneath(root: &File, folder: &Path, relative: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = File::options().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(folder.join(relative))?;
    let root = final_path(root)?;
    if root != folder || !final_path(&file)?.starts_with(&root) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

/// Default homes for state and config (XDG_STATE_HOME / XDG_CONFIG_HOME win).
pub fn data_dirs() -> (PathBuf, PathBuf) {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| r"C:\".into());
    let local = std::env::var_os("LOCALAPPDATA").map_or_else(|| profile.join(r"AppData\Local"), PathBuf::from);
    let roaming = std::env::var_os("APPDATA").map_or_else(|| profile.join(r"AppData\Roaming"), PathBuf::from);
    (local, roaming)
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    if path.as_os_str().to_string_lossy().starts_with(r"\\.\pipe") {
        return Ok(());
    }
    std::fs::create_dir_all(path)
}

/// A new file with the user state directory's inherited permissions.
pub fn private_file(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

pub(crate) fn open_state_temp(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)
}

pub fn is_link(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub fn can_replace(_: &Path) -> bool {
    true
}

pub fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}
