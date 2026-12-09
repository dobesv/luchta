//! Where discovery and graph construction read workspace files from.
//!
//! Production builds read the working tree ([`FileSystemManifests`]). `--since`
//! also builds the graph a base commit had, reading `package.json` and
//! `yarn.lock` out of the git tree without writing them to disk, so the reads
//! go through [`ManifestSource`].

use std::{
    fs,
    io::{self, Read},
    path::Path,
};

/// Reads `package.json` and `yarn.lock` files by absolute path.
pub trait ManifestSource {
    /// Reads the whole file at `path` as UTF-8. A missing file is an error of
    /// kind [`io::ErrorKind::NotFound`].
    fn read_to_string(&self, path: &Path) -> io::Result<String>;

    /// Reads at most `limit` bytes from the start of the file at `path`.
    fn read_prefix(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = self.read_to_string(path)?.into_bytes();
        bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(bytes)
    }
}

/// Reads files from the filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileSystemManifests;

impl ManifestSource for FileSystemManifests {
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn read_prefix(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let mut head = Vec::new();
        fs::File::open(path)?.take(limit).read_to_end(&mut head)?;
        Ok(head)
    }
}

/// An in-memory [`ManifestSource`] for tests, keyed by absolute path.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct MemoryManifests(pub(crate) std::collections::HashMap<std::path::PathBuf, String>);

#[cfg(test)]
impl MemoryManifests {
    pub(crate) fn new<const N: usize>(files: [(&str, &str); N]) -> Self {
        Self(
            files
                .into_iter()
                .map(|(path, contents)| (path.into(), contents.to_owned()))
                .collect(),
        )
    }
}

#[cfg(test)]
impl ManifestSource for MemoryManifests {
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.display().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::{io, path::Path};

    use super::{ManifestSource, MemoryManifests};

    #[test]
    fn default_read_prefix_truncates_to_limit() {
        let source = MemoryManifests::new([("/ws/yarn.lock", "__metadata:\n")]);
        let path = Path::new("/ws/yarn.lock");

        assert_eq!(source.read_prefix(path, 4).unwrap(), b"__me");
        assert_eq!(source.read_prefix(path, 0).unwrap(), b"");
        assert_eq!(source.read_prefix(path, 1_000).unwrap(), b"__metadata:\n");
    }

    #[test]
    fn default_read_prefix_propagates_read_errors() {
        let error = MemoryManifests::default()
            .read_prefix(Path::new("/ws/yarn.lock"), 4)
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
