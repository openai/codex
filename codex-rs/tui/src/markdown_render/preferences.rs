//! Content preferences shared by streaming and completed Markdown renderers.
//!
//! Seed before startup previews, then refresh when resolved session settings become active.
//! Tests isolate preferences per thread so parallel renderer tests cannot affect one another.

use codex_config::types::TuiRendering;

#[cfg(not(test))]
static RENDERING: std::sync::LazyLock<std::sync::RwLock<TuiRendering>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(TuiRendering::default()));

#[cfg(test)]
thread_local! {
    static RENDERING: std::cell::Cell<TuiRendering> = std::cell::Cell::new(TuiRendering::default());
}

pub(crate) fn init(rendering: TuiRendering) {
    #[cfg(not(test))]
    {
        *RENDERING
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = rendering;
    }
    #[cfg(test)]
    RENDERING.set(rendering);
}

pub(crate) fn current() -> TuiRendering {
    #[cfg(not(test))]
    {
        *RENDERING
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[cfg(test)]
    {
        RENDERING.get()
    }
}

#[cfg(test)]
#[path = "preferences_tests.rs"]
mod tests;

/// Cloud transcripts recognize sandbox: links, which never name files on the TUI host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum_macros::FromRepr)]
#[repr(u8)]
pub(crate) enum DocumentLinks {
    Disabled,
    Local,
    Cloud,
}

impl DocumentLinks {
    pub(crate) fn for_session(mode: crate::ThreadParamsMode, enabled: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else if mode == crate::ThreadParamsMode::Cloud {
            Self::Cloud
        } else {
            Self::Local
        }
    }
}

#[cfg(not(test))]
static DOCUMENT_LINKS: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(DocumentLinks::Disabled as u8);
#[cfg(test)]
thread_local! {
    static DOCUMENT_LINKS: std::cell::Cell<DocumentLinks> = const { std::cell::Cell::new(DocumentLinks::Disabled) };
}

pub(crate) fn set_document_links(mode: DocumentLinks) {
    #[cfg(not(test))]
    DOCUMENT_LINKS.store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    DOCUMENT_LINKS.set(mode);
}

/// Use the source transcript's policy for the synchronous paint and its layout cache.
pub(crate) fn with_document_links<T>(mode: DocumentLinks, render: impl FnOnce() -> T) -> T {
    struct Restore(DocumentLinks);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_document_links(self.0);
        }
    }

    let previous = document_links();
    if previous == mode {
        return render();
    }
    let _restore = Restore(previous);
    set_document_links(mode);
    render()
}

pub(crate) fn hide_transcript_destination(destination: &str) -> bool {
    if document_links() != DocumentLinks::Disabled {
        super::hide_reader_link_destination(destination)
    } else {
        super::hide_web_link_destination(destination)
    }
}

pub(crate) fn document_links() -> DocumentLinks {
    #[cfg(not(test))]
    {
        DocumentLinks::from_repr(DOCUMENT_LINKS.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(DocumentLinks::Disabled)
    }
    #[cfg(test)]
    {
        DOCUMENT_LINKS.get()
    }
}
