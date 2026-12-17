//! Atomic caller-path file publication with constant-memory streaming SHA-256 hashing.
//!
//! Shared by `save_download` (streaming completed Chrome downloads to a caller path without
//! loading multi-hundred-MB files into memory) and `take_screenshot(output_path)` (persisting
//! encoded screenshot bytes for durable records).

use std::{
    fs::{File, OpenOptions},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use krometrail_core::{
    ErrorCode, ErrorContext, KrometrailError, NonEmptyText, Result, RetryAdvice, SessionId,
    TargetId, ValidatedFilePath,
};
use sha2::{Digest as _, Sha256};

const STREAM_COPY_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PublishedLocalFile {
    pub(crate) output_path: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedOutputPath {
    parent: PathBuf,
    destination: PathBuf,
    display_path: String,
    overwrite: bool,
}

/// Validates a caller-supplied destination path before expensive work or file creation.
///
/// The parent directory must already exist as a directory, the destination must not be an existing
/// directory, and an existing destination file is refused unless `overwrite` is true.
pub(crate) fn prepare_output_path(
    output_path: &ValidatedFilePath,
    overwrite: bool,
    session_id: SessionId,
    target_id: Option<TargetId>,
) -> Result<PreparedOutputPath> {
    let dest = PathBuf::from(output_path.as_str());
    let Some(parent) = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Err(file_error(
            ErrorCode::InvalidInput,
            session_id,
            target_id,
            "output_path must include a parent directory and file name",
            "provide an absolute file path inside an existing directory",
        ));
    };
    if dest.file_name().is_none() {
        return Err(file_error(
            ErrorCode::InvalidInput,
            session_id,
            target_id,
            "output_path must name a file, not a directory",
            "provide an absolute file path ending in a file name",
        ));
    }
    let parent_meta = std::fs::metadata(parent).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            file_error(
                ErrorCode::NotFound,
                session_id,
                target_id,
                "output_path parent directory does not exist",
                "create the parent directory and retry",
            )
        } else {
            file_error(
                ErrorCode::PersistenceFailed,
                session_id,
                target_id,
                "output_path parent directory could not be inspected",
                "check directory permissions and retry",
            )
        }
    })?;
    if !parent_meta.is_dir() {
        return Err(file_error(
            ErrorCode::InvalidInput,
            session_id,
            target_id,
            "output_path parent is not a directory",
            "provide an absolute file path inside an existing directory",
        ));
    }
    match std::fs::symlink_metadata(&dest) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                return Err(file_error(
                    ErrorCode::InvalidInput,
                    session_id,
                    target_id,
                    "output_path points to an existing directory",
                    "provide a file path instead of a directory",
                ));
            }
            if !overwrite {
                return Err(file_error(
                    ErrorCode::InvalidInput,
                    session_id,
                    target_id,
                    "output_path already exists",
                    "pass overwrite: true to replace the existing file, or choose a new output_path",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(file_error(
                ErrorCode::PersistenceFailed,
                session_id,
                target_id,
                "output_path could not be inspected",
                "check filesystem permissions and retry",
            ));
        }
    }
    let canonical_parent = std::fs::canonicalize(parent).map_err(|_| {
        file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "output_path parent directory could not be resolved",
            "check directory permissions and retry",
        )
    })?;
    Ok(PreparedOutputPath {
        parent: canonical_parent,
        destination: dest,
        display_path: output_path.as_str().to_owned(),
        overwrite,
    })
}

/// Streams a local source file to `prepared` in 64 KiB chunks while computing SHA-256 on the fly,
/// fsyncing the sibling temporary file, and atomically publishing it to the destination path.
pub(crate) fn stream_copy_and_hash(
    source_path: &Path,
    expected_size: u64,
    prepared: &PreparedOutputPath,
    session_id: SessionId,
    target_id: Option<TargetId>,
) -> Result<PublishedLocalFile> {
    let mut source = File::open(source_path).map_err(|_| {
        file_error(
            ErrorCode::NotFound,
            session_id,
            target_id,
            "completed download file is no longer available",
            "list downloads and retry with an active completed download",
        )
    })?;
    let temp_path = prepared
        .parent
        .join(format!(".krometrail-export-{}.tmp", uuid::Uuid::new_v4()));
    let mut temp_file = create_temp_file(&temp_path).map_err(|_| {
        file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "could not create temporary file in output_path directory",
            "check permissions and free space in the destination directory",
        )
    })?;

    let mut buffer = vec![0u8; STREAM_COPY_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;

    let copy_result = (|| -> std::io::Result<()> {
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            temp_file.write_all(chunk)?;
            hasher.update(chunk);
            written = written.saturating_add(read as u64);
        }
        temp_file.sync_all()?;
        Ok(())
    })();

    if copy_result.is_err() {
        drop(temp_file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "failed while streaming download to output_path",
            "check permissions and free space in the destination directory and retry",
        ));
    }
    drop(temp_file);

    if written != expected_size {
        let _ = std::fs::remove_file(&temp_path);
        return Err(file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "download byte count changed during export",
            "list downloads to verify state and retry",
        ));
    }

    publish_temp_file(&temp_path, prepared, session_id, target_id)?;
    Ok(PublishedLocalFile {
        output_path: prepared.display_path.clone(),
        size_bytes: written,
        sha256: sha256_hex(hasher.finalize()),
    })
}

/// Writes an in-memory byte slice atomically to `prepared` and returns its size and SHA-256.
#[allow(dead_code)]
pub(crate) fn write_bytes_and_hash(
    bytes: &[u8],
    prepared: &PreparedOutputPath,
    session_id: SessionId,
    target_id: Option<TargetId>,
) -> Result<PublishedLocalFile> {
    let temp_path = prepared
        .parent
        .join(format!(".krometrail-export-{}.tmp", uuid::Uuid::new_v4()));
    let mut temp_file = create_temp_file(&temp_path).map_err(|_| {
        file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "could not create temporary file in output_path directory",
            "check permissions and free space in the destination directory",
        )
    })?;
    if temp_file
        .write_all(bytes)
        .and_then(|()| temp_file.sync_all())
        .is_err()
    {
        drop(temp_file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "failed while writing file to output_path",
            "check permissions and free space in the destination directory and retry",
        ));
    }
    drop(temp_file);
    publish_temp_file(&temp_path, prepared, session_id, target_id)?;
    Ok(PublishedLocalFile {
        output_path: prepared.display_path.clone(),
        size_bytes: bytes.len() as u64,
        sha256: sha256_hex(Sha256::digest(bytes)),
    })
}

fn publish_temp_file(
    temp_path: &Path,
    prepared: &PreparedOutputPath,
    session_id: SessionId,
    target_id: Option<TargetId>,
) -> Result<()> {
    let result = if prepared.overwrite {
        std::fs::rename(temp_path, &prepared.destination)
    } else {
        publish_without_overwrite(temp_path, &prepared.destination)
    };
    if let Err(error) = result {
        let _ = std::fs::remove_file(temp_path);
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(file_error(
                ErrorCode::InvalidInput,
                session_id,
                target_id,
                "output_path already exists",
                "pass overwrite: true to replace the existing file, or choose a new output_path",
            ));
        }
        return Err(file_error(
            ErrorCode::PersistenceFailed,
            session_id,
            target_id,
            "could not publish file to output_path",
            "check permissions in the destination directory and retry",
        ));
    }
    sync_dir(&prepared.parent);
    Ok(())
}

#[cfg(unix)]
fn publish_without_overwrite(temp_path: &Path, destination: &Path) -> std::io::Result<()> {
    // Hard-linking into place fails atomically with EEXIST if another writer raced us.
    std::fs::hard_link(temp_path, destination)?;
    let _ = std::fs::remove_file(temp_path);
    Ok(())
}

#[cfg(not(unix))]
fn publish_without_overwrite(temp_path: &Path, destination: &Path) -> std::io::Result<()> {
    if destination.try_exists()? {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(temp_path, destination)
}

fn create_temp_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(file) = File::open(dir) {
            let _ = file.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

pub(crate) fn sha256_hex(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn file_error(
    code: ErrorCode,
    session_id: SessionId,
    target_id: Option<TargetId>,
    message: &'static str,
    recovery: &'static str,
) -> KrometrailError {
    KrometrailError::new(
        code,
        NonEmptyText::new(message).expect("static file message is non-empty"),
    )
    .with_context(ErrorContext {
        session_id: Some(session_id),
        target_id,
        ..ErrorContext::default()
    })
    .with_retry(RetryAdvice::Never)
    .with_recovery(NonEmptyText::new(recovery).expect("static file recovery is non-empty"))
}
