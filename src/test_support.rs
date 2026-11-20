//! Helpers shared by the unit tests.
//!
//! Scratch directories live under the crate's scratch/, never the system temp
//! dir, and are removed when dropped. A socket path is used relative to the
//! crate root, the test's working directory, because the absolute path of a
//! checkout can exceed sun_path's 108 bytes.

use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A fresh directory under scratch/ named `<name>-<random>`.
pub fn scratch_dir(name: &str) -> TempDir {
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .tempdir_in(&scratch)
        .unwrap()
}

/// `path` relative to the crate root.
pub fn relative(path: &Path) -> PathBuf {
    path.strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap()
        .to_path_buf()
}
