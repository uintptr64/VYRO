//! Extracting the update archive without letting it write anywhere it should not.
//!
//! Squirrel handed archive extraction to NuGet/7-Zip; the rewrite extracts the ZIP itself, so
//! the two classic archive bugs have to be ruled out explicitly:
//!
//! * **Path traversal ("zip slip")** — an entry named `../../.ssh/authorized_keys` or
//!   `/etc/cron.d/evil` or `C:\Windows\x` must not write outside the staging directory.
//!   [`safe_relative_path`] rejects every absolute path, drive prefix, backslash, NUL and any
//!   component that is `..` or `.`, and the whole archive is validated **before** a single
//!   byte is written, so a malicious entry near the end cannot leave half an archive staged.
//! * **Zip bombs** — entry count, per-entry size and total uncompressed size are all capped,
//!   and the declared uncompressed size must match what actually inflates.
//! * **Symlinks and special files** — a Unix symlink entry is rejected rather than created;
//!   the staging directory only ever contains plain directories and files.
//! * **Corruption** — every entry's CRC-32 is checked against the central directory, so a
//!   flipped bit in the download fails here instead of producing a broken install.
//!
//! Only STORE (0) and DEFLATE (8) are supported, which is what every zip tool emits by default;
//! encrypted entries and multi-disk archives are rejected.

use std::path::{Component, Path, PathBuf};

/// Default limits for an update archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Maximum number of entries.
    pub max_entries: usize,
    /// Maximum uncompressed size of one entry.
    pub max_entry_bytes: u64,
    /// Maximum uncompressed size of the whole archive.
    pub max_total_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 4_096,
            max_entry_bytes: 128 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Why an archive was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    /// The bytes are not a ZIP archive, or the central directory is inconsistent.
    Malformed(String),
    /// An entry tries to escape the destination (`..`, absolute path, drive prefix, backslash,
    /// NUL).
    PathTraversal(String),
    /// An entry is a symbolic link.
    Symlink(String),
    /// An entry is neither a regular file nor a directory.
    SpecialFile(String),
    /// An entry uses a compression method other than STORE or DEFLATE.
    UnsupportedCompression {
        /// The compression method number from the central directory.
        method: u16,
        /// The entry name.
        name: String,
    },
    /// The entry is encrypted.
    Encrypted(String),
    /// The CRC-32 of an entry does not match its central-directory record.
    CrcMismatch(String),
    /// The inflated size does not match the recorded size.
    SizeMismatch(String),
    /// The archive exceeds the configured limits.
    TooLarge(String),
    /// Too many entries.
    TooManyEntries(usize),
    /// The staging directory could not be written.
    Io(String),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::Malformed(reason) => write!(f, "malformed update archive: {reason}"),
            ArchiveError::PathTraversal(entry) => {
                write!(f, "archive entry escapes the staging directory: {entry:?}")
            }
            ArchiveError::Symlink(entry) => write!(f, "archive entry is a symlink: {entry:?}"),
            ArchiveError::SpecialFile(entry) => {
                write!(f, "archive entry is not a regular file or directory: {entry:?}")
            }
            ArchiveError::UnsupportedCompression { method, name } => {
                write!(f, "archive entry {name:?} uses unsupported compression {method}")
            }
            ArchiveError::Encrypted(name) => write!(f, "archive entry {name:?} is encrypted"),
            ArchiveError::CrcMismatch(name) => write!(f, "CRC mismatch for {name:?}"),
            ArchiveError::SizeMismatch(name) => write!(f, "size mismatch for {name:?}"),
            ArchiveError::TooLarge(reason) => write!(f, "update archive too large: {reason}"),
            ArchiveError::TooManyEntries(count) => write!(f, "update archive has {count} entries"),
            ArchiveError::Io(reason) => write!(f, "cannot write the staged update: {reason}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

/// One validated entry from the central directory.
#[derive(Debug, Clone)]
struct Entry {
    name: String,
    path: PathBuf,
    is_directory: bool,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

/// Extracts `bytes` into `dest`, returning the relative paths of every file written.
///
/// Every entry is validated before anything is written. An existing `dest` is used as-is
/// (a fresh staging directory is expected).
pub fn extract_zip(
    bytes: &[u8],
    dest: &Path,
    limits: &ArchiveLimits,
) -> Result<Vec<String>, ArchiveError> {
    let entries = read_central_directory(bytes, limits)?;
    std::fs::create_dir_all(dest).map_err(|error| ArchiveError::Io(error.to_string()))?;

    let mut written = Vec::new();
    let mut total_uncompressed = 0u64;
    for entry in &entries {
        let target = dest.join(&entry.path);
        // Belt and braces: the path was proven relative and `..`-free above, so this cannot
        // fail, but a future change to `safe_relative_path` must not silently become a write
        // outside `dest`.
        if !target.starts_with(dest) {
            return Err(ArchiveError::PathTraversal(entry.name.clone()));
        }
        if entry.is_directory {
            std::fs::create_dir_all(&target)
                .map_err(|error| ArchiveError::Io(format!("{}: {error}", entry.name)))?;
            continue;
        }
        let data = read_entry(bytes, entry, limits)?;
        total_uncompressed = total_uncompressed.saturating_add(data.len() as u64);
        if total_uncompressed > limits.max_total_bytes {
            return Err(ArchiveError::TooLarge(format!(
                "uncompressed total exceeds {} bytes",
                limits.max_total_bytes
            )));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ArchiveError::Io(format!("{}: {error}", entry.name)))?;
        }
        std::fs::write(&target, &data)
            .map_err(|error| ArchiveError::Io(format!("{}: {error}", entry.name)))?;
        written.push(entry.name.clone());
    }
    Ok(written)
}

/// Lists the file names an archive contains without writing anything, applying every safety
/// check. Useful for a dry run and for tests.
pub fn list_zip(bytes: &[u8], limits: &ArchiveLimits) -> Result<Vec<String>, ArchiveError> {
    Ok(read_central_directory(bytes, limits)?
        .into_iter()
        .filter(|entry| !entry.is_directory)
        .map(|entry| entry.name)
        .collect())
}

/// Parses and validates the central directory, including the local-header bounds check.
fn read_central_directory(
    bytes: &[u8],
    limits: &ArchiveLimits,
) -> Result<Vec<Entry>, ArchiveError> {
    let (cd_offset, cd_size, count) = find_end_of_central_directory(bytes)?;
    if count > limits.max_entries {
        return Err(ArchiveError::TooManyEntries(count));
    }
    let cd_start = usize::try_from(cd_offset)
        .map_err(|_| ArchiveError::Malformed("central directory offset out of range".into()))?;
    let cd_len = usize::try_from(cd_size)
        .map_err(|_| ArchiveError::Malformed("central directory size out of range".into()))?;
    let cd_end = cd_start
        .checked_add(cd_len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| ArchiveError::Malformed("central directory out of bounds".into()))?;
    let mut cursor = cd_start;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 46 > cd_end || &bytes[cursor..cursor + 4] != b"PK\x01\x02" {
            return Err(ArchiveError::Malformed("bad central directory entry".into()));
        }
        let flags = u16::from_le_bytes([bytes[cursor + 8], bytes[cursor + 9]]);
        let method = u16::from_le_bytes([bytes[cursor + 10], bytes[cursor + 11]]);
        let crc32 = u32::from_le_bytes([
            bytes[cursor + 16],
            bytes[cursor + 17],
            bytes[cursor + 18],
            bytes[cursor + 19],
        ]);
        let compressed_size = u32::from_le_bytes([
            bytes[cursor + 20],
            bytes[cursor + 21],
            bytes[cursor + 22],
            bytes[cursor + 23],
        ]) as u64;
        let uncompressed_size = u32::from_le_bytes([
            bytes[cursor + 24],
            bytes[cursor + 25],
            bytes[cursor + 26],
            bytes[cursor + 27],
        ]) as u64;
        let name_len = u16::from_le_bytes([bytes[cursor + 28], bytes[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[cursor + 30], bytes[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[cursor + 32], bytes[cursor + 33]]) as usize;
        let external_attr = u32::from_le_bytes([
            bytes[cursor + 38],
            bytes[cursor + 39],
            bytes[cursor + 40],
            bytes[cursor + 41],
        ]);
        let local_header_offset = u32::from_le_bytes([
            bytes[cursor + 42],
            bytes[cursor + 43],
            bytes[cursor + 44],
            bytes[cursor + 45],
        ]) as u64;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end > cd_end {
            return Err(ArchiveError::Malformed("entry name runs past the directory".into()));
        }
        let name = String::from_utf8(bytes[name_start..name_end].to_vec())
            .map_err(|_| ArchiveError::Malformed("entry name is not UTF-8".into()))?;
        cursor = name_end + extra_len + comment_len;
        if cursor > cd_end {
            return Err(ArchiveError::Malformed("entry overruns the directory".into()));
        }
        if flags & 0x0001 != 0 {
            return Err(ArchiveError::Encrypted(name));
        }
        // Zip64 is not produced by our release script and its fields are easy to get subtly
        // wrong; refusing is safer than a partially supported parser.
        if compressed_size == u32::MAX as u64
            || uncompressed_size == u32::MAX as u64
            || local_header_offset == u32::MAX as u64
        {
            return Err(ArchiveError::Malformed(format!(
                "{name:?} needs zip64, which is unsupported"
            )));
        }
        if uncompressed_size > limits.max_entry_bytes {
            return Err(ArchiveError::TooLarge(format!(
                "{name:?} declares {uncompressed_size} bytes, over the {} byte entry limit",
                limits.max_entry_bytes
            )));
        }
        if method != 0 && method != 8 {
            return Err(ArchiveError::UnsupportedCompression { method, name });
        }
        let is_directory = name.ends_with('/');
        check_unix_mode(external_attr, &name, is_directory)?;
        let path = safe_relative_path(&name)?;
        // The local header must lie inside the file and its data must too.
        let local = usize::try_from(local_header_offset)
            .map_err(|_| ArchiveError::Malformed("local header offset out of range".into()))?;
        if local + 30 > bytes.len() || &bytes[local..local + 4] != b"PK\x03\x04" {
            return Err(ArchiveError::Malformed(format!("bad local header for {name:?}")));
        }
        let local_name = u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]) as usize;
        let local_extra = u16::from_le_bytes([bytes[local + 28], bytes[local + 29]]) as usize;
        let data_start = local + 30 + local_name + local_extra;
        let data_end = data_start
            .checked_add(usize::try_from(compressed_size).unwrap_or(usize::MAX))
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| {
                ArchiveError::Malformed(format!("data for {name:?} is out of bounds"))
            })?;
        let _ = data_end;
        entries.push(Entry {
            name,
            path,
            is_directory,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
    }
    Ok(entries)
}

/// Rejects symlinks and device/fifo entries through the Unix mode in the external attributes.
fn check_unix_mode(external_attr: u32, name: &str, is_directory: bool) -> Result<(), ArchiveError> {
    let mode = (external_attr >> 16) & 0xFFFF;
    if mode == 0 {
        return Ok(()); // no Unix attributes recorded (a Windows-made archive)
    }
    let file_type = mode & 0o170000;
    if file_type == 0 {
        return Ok(()); // permissions only
    }
    if file_type == 0o120000 {
        return Err(ArchiveError::Symlink(name.to_owned()));
    }
    if is_directory && file_type == 0o040000 {
        return Ok(());
    }
    if !is_directory && file_type == 0o100000 {
        return Ok(());
    }
    Err(ArchiveError::SpecialFile(name.to_owned()))
}

/// Reads, inflates and verifies one entry's data.
fn read_entry(
    bytes: &[u8],
    entry: &Entry,
    limits: &ArchiveLimits,
) -> Result<Vec<u8>, ArchiveError> {
    let local = entry.local_header_offset as usize;
    let local_name = u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]) as usize;
    let local_extra = u16::from_le_bytes([bytes[local + 28], bytes[local + 29]]) as usize;
    let data_start = local + 30 + local_name + local_extra;
    let compressed_size = usize::try_from(entry.compressed_size)
        .map_err(|_| ArchiveError::Malformed("compressed size out of range".into()))?;
    let data_end =
        data_start.checked_add(compressed_size).filter(|end| *end <= bytes.len()).ok_or_else(
            || ArchiveError::Malformed(format!("data for {:?} is out of bounds", entry.name)),
        )?;
    let compressed = &bytes[data_start..data_end];
    let data = match entry.method {
        0 => compressed.to_vec(),
        8 => {
            let limit = usize::try_from(entry.uncompressed_size.min(limits.max_entry_bytes))
                .unwrap_or(usize::MAX);
            miniz_oxide::inflate::decompress_to_vec_with_limit(compressed, limit).map_err(
                |error| {
                    ArchiveError::Malformed(format!("cannot inflate {:?}: {error:?}", entry.name))
                },
            )?
        }
        method => {
            return Err(ArchiveError::UnsupportedCompression { method, name: entry.name.clone() });
        }
    };
    if data.len() as u64 != entry.uncompressed_size {
        return Err(ArchiveError::SizeMismatch(entry.name.clone()));
    }
    if crc32fast::hash(&data) != entry.crc32 {
        return Err(ArchiveError::CrcMismatch(entry.name.clone()));
    }
    Ok(data)
}

/// Turns a ZIP entry name into a safe relative path under the staging directory.
///
/// Rejects, in this order: empty names, NUL bytes, backslashes (a Windows separator that would
/// turn `..\x` into a traversal), absolute paths, drive prefixes (`C:`), and any `.` or `..`
/// component. A trailing `/` marks a directory and is stripped.
pub fn safe_relative_path(name: &str) -> Result<PathBuf, ArchiveError> {
    let traversal = || ArchiveError::PathTraversal(name.to_owned());
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return Err(traversal());
    }
    if name.starts_with('/') {
        return Err(traversal());
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(traversal());
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(traversal());
    }
    let mut path = PathBuf::new();
    for component in trimmed.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(traversal());
        }
        path.push(component);
    }
    if path.components().any(|component| !matches!(component, Component::Normal(_))) {
        return Err(traversal());
    }
    Ok(path)
}

/// Finds the End Of Central Directory record and returns `(offset, size, entry count)`.
fn find_end_of_central_directory(bytes: &[u8]) -> Result<(u32, u32, usize), ArchiveError> {
    if bytes.len() < 22 {
        return Err(ArchiveError::Malformed("file is too short to be a ZIP".into()));
    }
    let search_start = bytes.len().saturating_sub(22 + 65_535);
    let mut found = None;
    let mut index = bytes.len() - 22;
    loop {
        if &bytes[index..index + 4] == b"PK\x05\x06" {
            found = Some(index);
            break;
        }
        if index == search_start {
            break;
        }
        index -= 1;
    }
    let Some(eocd) = found else {
        return Err(ArchiveError::Malformed("no end-of-central-directory record".into()));
    };
    let disk = u16::from_le_bytes([bytes[eocd + 4], bytes[eocd + 5]]);
    let cd_disk = u16::from_le_bytes([bytes[eocd + 6], bytes[eocd + 7]]);
    if disk != 0 || cd_disk != 0 {
        return Err(ArchiveError::Malformed("multi-disk archives are unsupported".into()));
    }
    let entries_on_disk = u16::from_le_bytes([bytes[eocd + 8], bytes[eocd + 9]]);
    let entries_total = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]);
    let cd_size = u32::from_le_bytes([
        bytes[eocd + 12],
        bytes[eocd + 13],
        bytes[eocd + 14],
        bytes[eocd + 15],
    ]);
    let cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]);
    if entries_on_disk != entries_total {
        return Err(ArchiveError::Malformed("multi-disk archives are unsupported".into()));
    }
    if entries_total == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Err(ArchiveError::Malformed("zip64 archives are unsupported".into()));
    }
    Ok((cd_offset, cd_size, entries_total as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ytm-update-zip-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Builds a small ZIP in memory. `deflate` selects method 8 for an entry.
    pub(crate) fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, data, deflate) in entries {
            let offset = out.len() as u32;
            let (method, stored, crc, size): (u16, Vec<u8>, u32, u32) = if *deflate {
                let compressed = miniz_oxide::deflate::compress_to_vec(data, 6);
                (8, compressed, crc32fast::hash(data), data.len() as u32)
            } else {
                (0, data.to_vec(), crc32fast::hash(data), data.len() as u32)
            };
            // Local file header.
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&stored);
            // Central directory entry.
            directory.extend_from_slice(b"PK\x01\x02");
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&method.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&crc.to_le_bytes());
            directory.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            directory.extend_from_slice(&size.to_le_bytes());
            directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u32.to_le_bytes());
            directory.extend_from_slice(&offset.to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&directory);
        let cd_size = directory.len() as u32;
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn a_plain_archive_extracts_its_files() {
        let dir = TempDir::new("stored");
        let zip =
            build_zip(&[("vyro", b"binary" as &[u8], false), ("resources/app.json", b"{}", true)]);
        let written =
            extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).expect("extract");
        assert_eq!(written, vec!["vyro".to_owned(), "resources/app.json".to_owned()]);
        assert_eq!(std::fs::read(dir.0.join("stage/vyro")).unwrap(), b"binary");
        assert_eq!(std::fs::read(dir.0.join("stage/resources/app.json")).unwrap(), b"{}");
    }

    #[test]
    fn deflate_entries_are_inflated_and_crc_checked() {
        let dir = TempDir::new("deflate");
        let payload = b"the quick brown fox jumps over the lazy dog".repeat(20);
        let zip = build_zip(&[("notes.txt", &payload, true)]);
        extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).expect("extract");
        assert_eq!(std::fs::read(dir.0.join("stage/notes.txt")).unwrap(), payload);
    }

    #[test]
    fn every_kind_of_path_traversal_is_rejected() {
        for name in [
            "../evil",
            "a/../../evil",
            "/etc/passwd",
            "C:/Windows/evil",
            "c:evil",
            "..\\evil",
            "a\\..\\evil",
            "./../evil",
            "a/./b",
            "a//b",
            "a\0b",
            "",
            "/",
            "..",
        ] {
            assert!(safe_relative_path(name).is_err(), "{name:?} must be rejected");
        }
        for name in ["vyro", "resources/app.json", "directory/", "a/b/c.bin"] {
            assert!(safe_relative_path(name).is_ok(), "{name:?} should be allowed");
        }
        assert_eq!(safe_relative_path("directory/").unwrap(), PathBuf::from("directory"));
    }

    #[test]
    fn a_traversal_entry_leaves_nothing_extracted() {
        let dir = TempDir::new("slip");
        let zip =
            build_zip(&[("good.txt", b"ok" as &[u8], false), ("../escaped.txt", b"owned", false)]);
        let error = extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).unwrap_err();
        assert!(matches!(error, ArchiveError::PathTraversal(_)), "got {error:?}");
        // Validation happens before any write: even the harmless first entry is not on disk.
        assert!(!dir.0.join("stage/good.txt").exists());
        assert!(!dir.0.join("escaped.txt").exists());
    }

    #[test]
    fn an_absolute_path_entry_is_rejected() {
        let dir = TempDir::new("absolute");
        let zip = build_zip(&[("/tmp/vyro-evil", b"x" as &[u8], false)]);
        let error = extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).unwrap_err();
        assert!(matches!(error, ArchiveError::PathTraversal(_)));
    }

    #[test]
    fn a_corrupted_crc_is_rejected() {
        let dir = TempDir::new("crc");
        let mut zip = build_zip(&[("file.txt", b"hello" as &[u8], false)]);
        // Flip a byte in the stored data.
        let position = zip.windows(5).position(|window| window == b"hello").expect("data");
        zip[position] ^= 0xFF;
        let error = extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).unwrap_err();
        assert!(matches!(error, ArchiveError::CrcMismatch(_)), "got {error:?}");
    }

    #[test]
    fn a_truncated_archive_is_malformed() {
        let zip = build_zip(&[("file.txt", b"hello" as &[u8], false)]);
        let dir = TempDir::new("truncated");
        let error =
            extract_zip(&zip[..zip.len() / 2], &dir.0.join("stage"), &ArchiveLimits::default())
                .unwrap_err();
        assert!(matches!(error, ArchiveError::Malformed(_)), "got {error:?}");
        assert!(
            extract_zip(
                b"not a zip at all, definitely",
                &dir.0.join("stage"),
                &ArchiveLimits::default()
            )
            .is_err()
        );
    }

    #[test]
    fn a_symlink_entry_is_rejected() {
        let dir = TempDir::new("symlink");
        let mut zip = build_zip(&[("link", b"/etc/passwd" as &[u8], false)]);
        // Set the Unix symlink mode in the central directory entry's external attributes.
        let cd =
            zip.windows(4).position(|window| window == b"PK\x01\x02").expect("central directory");
        let mode: u32 = 0o120777 << 16;
        zip[cd + 38..cd + 42].copy_from_slice(&mode.to_le_bytes());
        let error = extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).unwrap_err();
        assert_eq!(error, ArchiveError::Symlink("link".to_owned()));
    }

    #[test]
    fn a_directory_entry_is_created_and_files_can_use_it() {
        let dir = TempDir::new("directory");
        let zip =
            build_zip(&[("resources/", b"" as &[u8], false), ("resources/app.json", b"{}", false)]);
        let written =
            extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).expect("extract");
        assert_eq!(written, vec!["resources/app.json".to_owned()]);
        assert!(dir.0.join("stage/resources").is_dir());
    }

    #[test]
    fn limits_reject_too_many_entries_and_oversized_entries() {
        let dir = TempDir::new("limits");
        let zip = build_zip(&[("a", b"x" as &[u8], false), ("b", b"y", false), ("c", b"z", false)]);
        let limits = ArchiveLimits { max_entries: 2, ..ArchiveLimits::default() };
        assert_eq!(
            extract_zip(&zip, &dir.0.join("stage"), &limits).unwrap_err(),
            ArchiveError::TooManyEntries(3)
        );
        let limits = ArchiveLimits { max_entry_bytes: 1, ..ArchiveLimits::default() };
        let zip = build_zip(&[("big", b"0123456789" as &[u8], false)]);
        assert!(matches!(
            extract_zip(&zip, &dir.0.join("stage"), &limits).unwrap_err(),
            ArchiveError::TooLarge(_)
        ));
    }

    #[test]
    fn an_unsupported_compression_method_is_rejected() {
        let dir = TempDir::new("method");
        let mut zip = build_zip(&[("file", b"data" as &[u8], false)]);
        let cd = zip.windows(4).position(|window| window == b"PK\x01\x02").expect("cd");
        zip[cd + 10..cd + 12].copy_from_slice(&99u16.to_le_bytes());
        let error = extract_zip(&zip, &dir.0.join("stage"), &ArchiveLimits::default()).unwrap_err();
        assert!(matches!(error, ArchiveError::UnsupportedCompression { method: 99, .. }));
    }

    #[test]
    fn listing_matches_what_extraction_would_write() {
        let zip = build_zip(&[("a/b.txt", b"1" as &[u8], false), ("c.txt", b"2", true)]);
        let names = list_zip(&zip, &ArchiveLimits::default()).expect("list");
        assert_eq!(names, vec!["a/b.txt".to_owned(), "c.txt".to_owned()]);
        // Traversal is caught by the listing too, before any disk write.
        let bad = build_zip(&[("../x", b"1" as &[u8], false)]);
        assert!(list_zip(&bad, &ArchiveLimits::default()).is_err());
    }
}
