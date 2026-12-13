//! Private creation and descriptor-relative removal on local Unix filesystems.

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, mkdirat, open, openat, unlinkat};

use super::{DirectoryIdentity, Root, invalid_directory};

#[cfg(target_os = "macos")]
const MNT_LOCAL: u32 = 0x1000;

fn flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

pub(super) fn open_parent(path: &Path) -> io::Result<File> {
    let parent = File::from(open(path, flags(), Mode::empty())?);
    let metadata = parent.metadata()?;
    let owner = rustix::process::geteuid().as_raw();

    // A sticky system temp directory protects an entry owned by this user.
    if (metadata.uid() != owner && metadata.uid() != 0)
        || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0)
    {
        return Err(invalid_directory());
    }

    #[cfg(target_os = "macos")]
    if rustix::fs::fstatfs(&parent)?.f_flags & MNT_LOCAL == 0 {
        return Err(invalid_directory());
    }

    #[cfg(target_os = "linux")]
    if matches!(
        rustix::fs::fstatfs(&parent)?.f_type,
        rustix::fs::NFS_SUPER_MAGIC | 0xff53_4d42 | 0xfe53_4d42 | 0x517b
    ) {
        // Known NFS, CIFS, SMB2 and SMB mounts.
        return Err(invalid_directory());
    }

    Ok(parent)
}

pub(super) fn create(path: &Path, parent: File, name: &str) -> io::Result<Root> {
    mkdirat(&parent, name, Mode::RWXU)?;

    let opened = (|| {
        let directory = File::from(openat(&parent, name, flags(), Mode::empty())?);
        let identity = DirectoryIdentity::from_directory(&directory)?;
        Ok::<_, io::Error>((directory, identity))
    })();

    let (directory, identity) = match opened {
        Ok(pair) => pair,
        Err(error) => {
            unlinkat(&parent, name, AtFlags::REMOVEDIR)?;
            return Err(error);
        }
    };

    Ok(Root {
        path: path.join(name),
        directory,
        identity,
        parent,
    })
}

impl Root {
    pub(super) fn check(&self) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(invalid_directory)?;
        let name = self.path.file_name().ok_or_else(invalid_directory)?;
        let current = File::from(open(parent, flags(), Mode::empty())?);
        let entry = File::from(openat(&self.parent, name, flags(), Mode::empty())?);

        if DirectoryIdentity::from_directory(&current)?
            != DirectoryIdentity::from_directory(&self.parent)?
            || DirectoryIdentity::from_directory(&entry)? != self.identity
        {
            return Err(invalid_directory());
        }

        Ok(())
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        clear(&self.directory, self.directory.metadata()?.dev())
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        self.check()?;
        let name = self.path.file_name().ok_or_else(invalid_directory)?;
        unlinkat(&self.parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

fn clear(directory: &File, device: u64) -> io::Result<()> {
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();

        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }

        match entry.file_type() {
            FileType::Directory => {
                let child = File::from(openat(directory, name, flags(), Mode::empty())?);

                if child.metadata()?.dev() != device {
                    return Err(invalid_directory());
                }

                clear(&child, device)?;
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            FileType::RegularFile => unlinkat(directory, name, AtFlags::empty())?,
            _ => return Err(invalid_directory()),
        }
    }

    Ok(())
}
