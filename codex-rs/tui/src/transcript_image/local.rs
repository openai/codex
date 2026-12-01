//! Read one bounded revision of a local file for both preview decode attempts.

use std::fs::File;
use std::fs::Metadata;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::image_decode;
use crate::image_decode::Preview;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct ImageFile {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

impl ImageFile {
    pub(crate) fn at(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        (metadata.is_file() && metadata.len() <= 32 * 1024 * 1024).then(|| Self {
            path: path.to_owned(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        metadata.is_file()
            && metadata.len() == self.len
            && metadata.modified().ok() == self.modified
    }

    pub(super) fn read(&self) -> Option<Preview> {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A queued photo can be replaced by a FIFO before the worker opens it.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options.open(&self.path).ok()?;
        if !self.matches(&file.metadata().ok()?) {
            return None;
        }
        // Bound the read even if the file grows after checking the open handle.
        let mut bytes = vec![0; self.len as usize];
        file.read_exact(&mut bytes).ok()?;
        let format = image::guess_format(&bytes)
            .or_else(|_| image::ImageFormat::from_path(&self.path))
            .ok()?;
        image_decode::decode_preview(&bytes, format).ok()
    }
}
