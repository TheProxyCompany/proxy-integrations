use super::{MessagesError, SentAttachment};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) struct Attachment {
    pub(super) receipt: SentAttachment,
    #[cfg(target_os = "macos")]
    file: std::fs::File,
}

#[cfg(target_os = "macos")]
pub(super) use native::{discard_staged, review_bytes, stage_reviewed, validate_attachment};

#[cfg(not(target_os = "macos"))]
pub(super) fn stage_reviewed(
    _: &Path,
    _: &Path,
    _: &str,
    _: &str,
    _: &str,
) -> io::Result<(PathBuf, SentAttachment)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Messages attachments require macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn validate_attachment(_: &Path) -> Result<Attachment, MessagesError> {
    Err(MessagesError::InvalidArgument(
        "Messages attachments require macOS".into(),
    ))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn review_bytes(_: &mut Attachment) -> io::Result<(String, &'static str, Vec<u8>)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Messages attachments require macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn discard_staged(_: &Path) {}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
    use std::io::{Read, Seek};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Component;
    use std::time::Duration;

    const MAX_ATTACHMENT_BYTES: u64 = 20_000_000;
    const STAGING_PREFIX: &str = "proxy-message-";
    const STAGING_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

    fn invalid(message: &str) -> MessagesError {
        MessagesError::InvalidArgument(format!("attachment_path {message}"))
    }

    fn volume_relative(path: &Path) -> &Path {
        path.strip_prefix("/system/volumes/data")
            .or_else(|_| path.strip_prefix("/"))
            .unwrap_or(path)
    }

    fn path_is_forbidden(path: &Path, data_root: Option<&Path>) -> bool {
        let folded = PathBuf::from(path.to_string_lossy().to_ascii_lowercase());
        let relative = volume_relative(&folded);
        relative.components().any(|part| match part {
            Component::Normal(name) => name.as_bytes().starts_with(b".") || name == "keychains",
            Component::ParentDir => true,
            _ => false,
        }) || relative.starts_with("etc")
            || relative.starts_with("private/etc")
            || relative.ancestors().any(|ancestor| {
                ancestor.ends_with("library/messages")
                    || ancestor.ends_with("library/application support")
            })
            || dirs::home_dir()
                .map(|home| home.join("Proxy"))
                .into_iter()
                .chain(data_root.map(Path::to_owned))
                .flat_map(|root| {
                    let canonical = std::fs::canonicalize(&root).ok();
                    std::iter::once(root).chain(canonical)
                })
                .any(|root| {
                    root.is_absolute()
                        && relative.starts_with(volume_relative(Path::new(
                            &root.to_string_lossy().to_ascii_lowercase(),
                        )))
                })
    }

    fn resolved_path(file: &File) -> io::Result<PathBuf> {
        let mut buffer = [0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let path = std::ffi::CStr::from_bytes_until_nul(&buffer).map_err(io::Error::other)?;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
    }

    fn media_type(file: &mut File, path: &Path) -> io::Result<&'static str> {
        let mut header = [0; 12];
        file.rewind()?;
        let count = file.read(&mut header)?;
        header_media_type(&header[..count], path)
    }

    fn header_media_type(header: &[u8], path: &Path) -> io::Result<&'static str> {
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match extension.as_str() {
            "jpg" | "jpeg" | "png" if header.starts_with(&[0xff, 0xd8, 0xff]) => Ok("image/jpeg"),
            "png" | "jpg" | "jpeg" if header.starts_with(b"\x89PNG") => Ok("image/png"),
            "gif" if header.starts_with(b"GIF8") => Ok("image/gif"),
            "mp4" if header.get(4..8) == Some(b"ftyp") => Ok("video/mp4"),
            "mov" if header.get(4..8) == Some(b"ftyp") => Ok("video/quicktime"),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a JPEG, PNG, GIF, MP4 or MOV file",
            )),
        }
    }

    pub(in crate::messages) fn validate_attachment(
        path: &Path,
    ) -> Result<Attachment, MessagesError> {
        let data_root = std::env::var_os("PROXY_DATA_ROOT").map(PathBuf::from);
        validate_attachment_with_data_root(path, data_root.as_deref())
    }

    fn validate_attachment_with_data_root(
        path: &Path,
        data_root: Option<&Path>,
    ) -> Result<Attachment, MessagesError> {
        if !path.is_absolute() {
            return Err(invalid("must be an absolute local file path"));
        }
        if path_is_forbidden(path, data_root) {
            return Err(invalid("must not name a private file"));
        }
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| invalid("must be an existing readable regular file"))?;
        let metadata = file.metadata().map_err(|_| invalid("must be readable"))?;
        if !metadata.is_file() {
            return Err(invalid("must be a regular file"));
        }
        if metadata.nlink() != 1 {
            return Err(invalid(
                "cannot be a hardlinked file; copy it to a standalone file and retry",
            ));
        }
        let resolved = resolved_path(&file).map_err(|_| invalid("could not be resolved"))?;
        if !resolved.is_absolute() || path_is_forbidden(&resolved, data_root) {
            return Err(invalid("must not name a private file"));
        }
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
            return Err(invalid("must be readable"));
        }
        let size_bytes = metadata.len();
        if !(1..=MAX_ATTACHMENT_BYTES).contains(&size_bytes) {
            return Err(invalid("must contain 1 to 20,000,000 bytes"));
        }
        let mime_type =
            media_type(&mut file, &resolved).map_err(|error| invalid(&error.to_string()))?;
        file.rewind().map_err(|_| invalid("must support seeking"))?;
        Ok(Attachment {
            receipt: SentAttachment {
                path: path.to_path_buf(),
                mime_type,
                size_bytes,
            },
            file,
        })
    }

    fn importable_file_name(path: &Path, mime_type: &str) -> PathBuf {
        let name = PathBuf::from(path.file_name().unwrap_or_default());
        match mime_type {
            "image/jpeg"
                if name
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png")) =>
            {
                name.with_extension("jpg")
            }
            "image/png"
                if name.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
                }) =>
            {
                name.with_extension("png")
            }
            _ => name,
        }
    }

    pub(in crate::messages) fn review_bytes(
        attachment: &mut Attachment,
    ) -> io::Result<(String, &'static str, Vec<u8>)> {
        let receipt = &attachment.receipt;
        let filename = importable_file_name(&receipt.path, receipt.mime_type);
        attachment.file.rewind()?;
        let mut bytes = Vec::with_capacity(receipt.size_bytes as usize);
        (&mut attachment.file)
            .take(MAX_ATTACHMENT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != receipt.size_bytes
            || header_media_type(&bytes, &filename)? != receipt.mime_type
        {
            return Err(io::Error::other("Attachment changed before review"));
        }
        let filename = filename
            .into_os_string()
            .into_string()
            .map_err(|_| io::Error::other("Invalid attachment name"))?;
        Ok((filename, receipt.mime_type, bytes))
    }

    fn staging_root(chat_db_path: &Path) -> io::Result<PathBuf> {
        if let Some(parent) = chat_db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            return Ok(parent.join(".proxy-staging"));
        }
        let home = dirs::home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Home directory unavailable"))?;
        Ok(home.join("Library/Messages/.proxy-staging"))
    }

    pub(in crate::messages) fn stage_reviewed(
        chat_db_path: &Path,
        source: &Path,
        filename: &str,
        expected_mime: &str,
        digest: &str,
    ) -> io::Result<(PathBuf, SentAttachment)> {
        let name = Path::new(filename);
        if name.file_name() != Some(name.as_os_str()) {
            return Err(io::Error::other("Invalid attachment name"));
        }
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(source)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || !(1..=MAX_ATTACHMENT_BYTES).contains(&metadata.len())
        {
            return Err(io::Error::other("The reviewed attachment is unavailable"));
        }
        let mime_type = media_type(&mut file, name)?;
        if mime_type != expected_mime {
            return Err(io::Error::other(
                "Attachment differs from the reviewed copy",
            ));
        }
        let mut attachment = Attachment {
            file,
            receipt: SentAttachment {
                path: name.into(),
                mime_type,
                size_bytes: metadata.len(),
            },
        };
        let root = staging_root(chat_db_path)?;
        let staged = stage_in(&mut attachment, &root, digest)?;
        Ok((staged, attachment.receipt))
    }

    fn stage_in(
        attachment: &mut Attachment,
        root: &Path,
        expected_digest: &str,
    ) -> io::Result<PathBuf> {
        if let Err(err) = DirBuilder::new().recursive(true).mode(0o700).create(root) {
            if err.kind() == io::ErrorKind::PermissionDenied {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Proxy needs Full Disk Access to stage attachments in {}: {err}",
                        root.display()
                    ),
                ));
            }
            return Err(err);
        }
        let root_handle = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)?;
        root_handle.set_permissions(Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(root)?.flatten() {
            if !entry
                .file_name()
                .as_bytes()
                .starts_with(STAGING_PREFIX.as_bytes())
            {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                let _ = fs::remove_file(path);
            } else if metadata.is_dir()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.elapsed().ok())
                    .is_some_and(|age| age > STAGING_RETENTION)
            {
                let _ = fs::remove_dir_all(path);
            }
        }
        let directory = root.join(format!("{STAGING_PREFIX}{}", uuid::Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&directory)?;
        let result = (|| {
            let dest = directory.join(importable_file_name(
                &attachment.receipt.path,
                attachment.receipt.mime_type,
            ));
            let mut output = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dest)?;
            attachment.file.rewind()?;
            let copied = io::copy(
                &mut (&mut attachment.file).take(MAX_ATTACHMENT_BYTES + 1),
                &mut output,
            )?;
            if !(1..=MAX_ATTACHMENT_BYTES).contains(&copied)
                || media_type(&mut output, &dest)? != attachment.receipt.mime_type
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Attachment changed during staging",
                ));
            }
            output.rewind()?;
            let mut hash = Sha256::new();
            if io::copy(&mut output.take(MAX_ATTACHMENT_BYTES + 1), &mut hash)? != copied
                || hex::encode(hash.finalize()) != expected_digest
            {
                return Err(io::Error::other(
                    "Attachment differs from the reviewed copy",
                ));
            }
            attachment.receipt.size_bytes = copied;
            Ok(dest)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(directory);
        }
        result
    }

    /// Removes the staged copy once the transfer has reached a verdict, so a
    /// resolved send does not leave the reviewed bytes on disk until the next
    /// sweep. Only a directory this module created is removed.
    pub(in crate::messages) fn discard_staged(staged: &Path) {
        let Some(directory) = staged.parent() else {
            return;
        };
        let Some(name) = directory.file_name() else {
            return;
        };
        if !name.as_bytes().starts_with(STAGING_PREFIX.as_bytes()) {
            return;
        }
        let Some(root) = directory.parent() else {
            return;
        };
        if root
            .file_name()
            .map(|it| it != ".proxy-staging")
            .unwrap_or(true)
        {
            return;
        }
        let Ok(metadata) = fs::symlink_metadata(directory) else {
            return;
        };
        if metadata.is_dir() {
            let _ = fs::remove_dir_all(directory);
        }
    }
}
