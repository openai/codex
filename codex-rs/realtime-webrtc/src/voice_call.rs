//! Cross-terminal ownership of a logical call, including the gaps between media attempts.
//! A contender holds the request lock while waiting for the call lock. The owner watches
//! for that contention and stops. Neither process has to clean up a persisted request.

use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::OnceCell;

use crate::ConnectionError;

const POLL: Duration = Duration::from_millis(/*millis*/ 200);

#[derive(Clone)]
pub struct VoiceCall {
    pub(crate) media_path: PathBuf,
    // Keep both descriptors open, but only the call lock held, after claiming.
    owner: Arc<OnceCell<(File, File)>>,
}

impl VoiceCall {
    pub fn new(media_path: PathBuf) -> Self {
        Self {
            media_path,
            owner: Arc::default(),
        }
    }

    /// Reserve before starting the helper so slow initialization cannot reclaim voice from a newer call.
    pub(crate) async fn claim(&self) -> anyhow::Result<()> {
        let claim = self.owner.get_or_try_init(|| async {
            let call = open_voice_lock(&self.media_path.with_extension("call"))?;
            let request = open_voice_lock(&self.media_path.with_extension("request"))?;
            for file in [&request, &call] {
                while !try_lock(file)? {
                    tokio::time::sleep(POLL).await;
                }
            }
            request.unlock()?;
            Ok::<_, io::Error>((call, request))
        });
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), claim)
            .await
            .map_err(|_| ConnectionError::VoiceInUse)??;
        Ok(())
    }

    pub async fn takeover_requested(self) -> io::Result<()> {
        loop {
            if let Some((_, request)) = self.owner.get() {
                if !try_lock(request)? {
                    return Ok(());
                }
                request.unlock()?;
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub fn open_voice_lock(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::Error::other("voice lock path must be absolute"));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
