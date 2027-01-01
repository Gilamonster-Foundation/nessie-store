//! The SFTP requests, one method each.

use super::{MAX_READ, NAMES_PER_REPLY, Need, Open, OpenFile, Reply, Sftp, blocking, denied};
use crate::{Role, attrs, paths};
use bytes::Bytes;
use nessie_workspace::{Error as MountError, OpenFlags, SetAttrs};
use russh_sftp::extensions::{
    self, FsyncExtension, PosixRenameExtension, Statvfs, StatvfsExtension,
};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags as Pflags, Packet,
    SftpHandle, SftpString, Status, StatusCode, Version,
};
use russh_sftp::server::StatusReply;
use std::collections::HashMap;

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusReply;

    fn unimplemented(&self) -> StatusReply {
        StatusCode::OpUnsupported.into()
    }

    async fn init(&mut self, _version: u32, _: HashMap<String, String>) -> Reply<Version> {
        let mut reply = Version::new();
        for (name, version) in [
            (extensions::POSIX_RENAME, "1"),
            (extensions::STATVFS, "2"),
            (extensions::FSYNC, "1"),
        ] {
            reply.extensions.insert(name.to_owned(), version.to_owned());
        }
        Ok(reply)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: Pflags,
        attrs: FileAttributes,
    ) -> Reply<Handle> {
        self.room()?;
        let how = OpenFlags {
            read: pflags.contains(Pflags::READ),
            write: pflags.contains(Pflags::WRITE),
            append: pflags.contains(Pflags::APPEND),
            create: pflags.contains(Pflags::CREATE),
            truncate: pflags.contains(Pflags::TRUNCATE),
            exclusive: pflags.contains(Pflags::EXCLUDE),
        };
        let need = if how.create {
            Need::Name
        } else if how.write || how.append || how.truncate {
            Need::Change
        } else {
            Need::Look
        };
        let Some(spot) = self.locate(&filename, need)? else {
            return Err(StatusCode::Failure.with_message("/ is a directory"));
        };
        let may_change = spot.role >= Role::Write;
        let executable = how.create && attrs::wants_executable(&attrs);
        let file = self
            .at(spot, move |mount, path| {
                // As with open(2), the mode sent applies only to a file this
                // call creates.
                let creates =
                    executable && matches!(mount.stat(path), Err(MountError::NotFound(_)));
                let handle = mount.open_file(path, how)?;
                if creates {
                    let bit = SetAttrs {
                        executable: Some(true),
                        ..SetAttrs::default()
                    };
                    if let Err(e) = mount.set_attrs(path, bit) {
                        // The client never learns this handle, so nobody
                        // else would close it.
                        let _ = mount.close(handle);
                        return Err(e);
                    }
                }
                Ok(OpenFile {
                    mount: mount.clone(),
                    handle,
                    path: path.clone(),
                    may_change,
                })
            })
            .await?;
        Ok(self.keep(id, Open::File(file)))
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Reply<Status> {
        match self.open.remove(handle.as_bytes()) {
            None => return Err(StatusCode::Failure.with_message("not an open handle")),
            Some(Open::Dir(_)) => {}
            Some(Open::File(file)) => blocking(move || file.mount.close(file.handle)).await?,
        }
        Ok(attrs::ok(id))
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Reply<Data> {
        let file = self.file(&handle)?;
        let len = len.min(MAX_READ) as usize;
        let data = blocking(move || file.mount.read(file.handle, offset, len)).await?;
        if data.is_empty() {
            return Err(StatusCode::Eof.into());
        }
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Reply<Status> {
        let file = self.file(&handle)?;
        blocking(move || file.mount.write(file.handle, offset, &data)).await?;
        Ok(attrs::ok(id))
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Reply<Attrs> {
        self.attrs(id, &path).await
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Reply<Attrs> {
        self.attrs(id, &path).await
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Reply<Attrs> {
        let file = self.file(&handle)?;
        let login = self.login.clone();
        let attrs =
            blocking(move || Ok(attrs::wire(&file.mount.stat(&file.path)?, &login))).await?;
        Ok(Attrs { id, attrs })
    }

    async fn setstat(&mut self, id: u32, path: SftpString, attrs: FileAttributes) -> Reply<Status> {
        let want = attrs::changes(&attrs);
        self.on(&path, Need::Change, move |mount, path| {
            mount.set_attrs(path, want)
        })
        .await?;
        Ok(attrs::ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: SftpHandle,
        attrs: FileAttributes,
    ) -> Reply<Status> {
        let file = self.file(&handle)?;
        // A handle a read-only login holds can read, and that is all.
        if !file.may_change {
            return Err(denied());
        }
        let want = attrs::changes(&attrs);
        blocking(move || file.mount.set_attrs(&file.path, want)).await?;
        Ok(attrs::ok(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Reply<Handle> {
        self.room()?;
        let login = self.login.clone();
        // `.` and `..` are left out: `sftp` and `sshfs` list without them.
        let files = match self.locate(&path, Need::Look)? {
            None => self
                .mounts
                .visible(&login)
                .into_iter()
                .map(|volume| File::new(volume, attrs::directory(self.started, &login)))
                .collect(),
            Some(spot) => {
                self.at(spot, move |mount, path| {
                    let entries = mount.read_dir(path)?;
                    Ok(entries
                        .into_iter()
                        .map(|entry| attrs::listed(entry.name, attrs::wire(&entry.attrs, &login)))
                        .collect::<Vec<_>>())
                })
                .await?
            }
        };
        Ok(self.keep(id, Open::Dir(files)))
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Reply<Name> {
        let Some(Open::Dir(rest)) = self.open.get_mut(handle.as_bytes()) else {
            return Err(StatusCode::Failure.with_message("not an open directory"));
        };
        if rest.is_empty() {
            return Err(StatusCode::Eof.into());
        }
        let take = rest.len().min(NAMES_PER_REPLY);
        Ok(Name {
            id,
            files: rest.drain(..take).collect(),
        })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Reply<Status> {
        self.on(&filename, Need::Name, |mount, path| mount.remove(path))
            .await?;
        Ok(attrs::ok(id))
    }

    async fn mkdir(&mut self, id: u32, path: SftpString, _: FileAttributes) -> Reply<Status> {
        self.on(&path, Need::Name, |mount, path| mount.mkdir(path))
            .await?;
        Ok(attrs::ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Reply<Status> {
        self.on(&path, Need::Name, |mount, path| mount.rmdir(path))
            .await?;
        Ok(attrs::ok(id))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Reply<Name> {
        let parts = paths::normalize(path.as_bytes()).ok_or(StatusCode::NoSuchFile)?;
        Ok(Name {
            id,
            files: vec![File::dummy(paths::absolute(&parts))],
        })
    }

    async fn rename(&mut self, id: u32, oldpath: SftpString, newpath: SftpString) -> Reply<Status> {
        self.rename_to(id, &oldpath, &newpath).await
    }

    async fn readlink(&mut self, id: u32, path: SftpString) -> Reply<Name> {
        let target = self
            .on(&path, Need::Look, |mount, path| mount.read_link(path))
            .await?;
        Ok(Name {
            id,
            files: vec![File::dummy(target)],
        })
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: SftpString,
        targetpath: SftpString,
    ) -> Reply<Status> {
        // OpenSSH sends the two the other way round from the draft, and every
        // client follows OpenSSH: the first is the target, the second the link.
        let (target, link) = (linkpath, targetpath);
        let target = target
            .into_string()
            .map_err(|_| StatusCode::Failure.with_message("the link target is not UTF-8"))?;
        self.on(&link, Need::Name, move |mount, path| {
            mount.symlink(path, &target)
        })
        .await?;
        Ok(attrs::ok(id))
    }

    async fn extended(&mut self, id: u32, request: String, data: Vec<u8>) -> Reply<Packet> {
        let mut data = Bytes::from(data);
        let bad = |_| StatusReply::from(StatusCode::BadMessage);
        match request.as_str() {
            extensions::POSIX_RENAME => {
                let args: PosixRenameExtension =
                    russh_sftp::de::from_bytes(&mut data).map_err(bad)?;
                let done = self.rename_to(id, &args.oldpath, &args.newpath).await?;
                Ok(done.into())
            }
            extensions::FSYNC => {
                let args: FsyncExtension = russh_sftp::de::from_bytes(&mut data).map_err(bad)?;
                let file = self.file(&args.handle)?;
                blocking(move || file.mount.fsync(file.handle)).await?;
                Ok(attrs::ok(id).into())
            }
            extensions::STATVFS => {
                let args: StatvfsExtension = russh_sftp::de::from_bytes(&mut data).map_err(bad)?;
                self.locate(&args.path, Need::Look)?;
                // A volume has no block device behind it. Fixed numbers with
                // plenty of room keep `df` and free-space checks content.
                let reply = Statvfs {
                    block_size: 4096,
                    fragment_size: 4096,
                    blocks: 1 << 28,
                    blocks_free: 1 << 27,
                    blocks_avail: 1 << 27,
                    inodes: 1 << 24,
                    inodes_free: 1 << 23,
                    inodes_avail: 1 << 23,
                    fs_id: 0,
                    flags: 0,
                    name_max: 255,
                };
                let data = russh_sftp::ser::to_bytes(&reply).map_err(bad)?.to_vec();
                Ok(Packet::ExtendedReply(ExtendedReply { id, data }))
            }
            // `hardlink@openssh.com` too: a volume has no hard links.
            _ => Err(StatusCode::OpUnsupported.into()),
        }
    }
}
