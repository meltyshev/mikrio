//! Protect the fixture at creation and pin directories against rename.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationByHandleW};

use super::{DirectoryIdentity, Root, invalid_directory};
use crate::windows::{fixture_directory, open_directory, unlink, unlink_handle};

const DRIVE_FIXED: u32 = 3;
const FILE_PERSISTENT_ACLS: u32 = 8;

#[allow(
    unsafe_code,
    reason = "Windows volume type and ACL support require OS FFI"
)]
pub(super) fn open_parent(parent: &Path) -> io::Result<File> {
    let Some(Component::Prefix(prefix)) = parent.components().next() else {
        return Err(invalid_directory());
    };

    let Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return Err(invalid_directory());
    };

    let drive = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    let directory = open_directory(parent)?;
    let mut flags = 0;

    // SAFETY: drive is NUL terminated. The handle and flags output stay
    // live for the synchronous query of the actual parent volume.
    let local = unsafe {
        GetDriveTypeW(drive.as_ptr()) == DRIVE_FIXED
            && GetVolumeInformationByHandleW(
                directory.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut flags,
                ptr::null_mut(),
                0,
            ) != 0
    };

    if !local || flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(invalid_directory());
    }

    Ok(directory)
}

pub(super) fn create(path: &Path, parent: File, name: &str) -> io::Result<Root> {
    let directory = fixture_directory(&parent, name, true)?;

    let identity = match DirectoryIdentity::from_directory(&directory) {
        Ok(identity) => identity,
        Err(error) => {
            unlink_handle(&directory)?;
            return Err(error);
        }
    };

    Ok(Root {
        path: path.join(name),
        parent,
        directory,
        identity,
    })
}

impl Root {
    pub(super) fn check(&self) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(invalid_directory)?;
        let current = open_directory(parent)?;

        if DirectoryIdentity::from_directory(&current)?
            != DirectoryIdentity::from_directory(&self.parent)?
            || DirectoryIdentity::from_directory(&open_directory(&self.path)?)? != self.identity
        {
            return Err(invalid_directory());
        }

        Ok(())
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        clear(&self.directory, &self.path)
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        self.check()?;
        unlink_handle(&self.directory)
    }
}

fn clear(directory: &File, path: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;

        let name = entry.file_name();
        let name = name.to_str().ok_or_else(invalid_directory)?;

        if entry.file_type()?.is_dir() {
            let child = fixture_directory(directory, name, false)?;
            clear(&child, &entry.path())?;
            unlink_handle(&child)?;
        } else {
            unlink(directory, name)?;
        }
    }

    Ok(())
}
