//! A file's bytes without reading it into private memory.

use std::path::Path;
use std::sync::Arc;

/// Maps `path` read-only, or `None` if it is missing, empty or cannot be
/// mapped. The pages are the file's own: shared, and brought in as used.
///
/// For files nothing rewrites in place, such as installed system fonts: the
/// bytes of a changed file would change under the reader. Windows refuses to
/// truncate a mapped file.
#[allow(unsafe_code)]
pub fn map_file(path: &Path) -> Option<Arc<dyn AsRef<[u8]> + Send + Sync>> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: see above; the mapping is read-only and owns its own handle.
    let map = unsafe { memmap2::Mmap::map(&file) }.ok().filter(|map| !map.is_empty())?;
    Some(Arc::new(map))
}
