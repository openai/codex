//! Only events, timers, worker results and fixed control messages may compete with input.
//! Each wait must be cancellation-safe when a different arm wins.

// Keep Tokio's guards and unbiased scheduling. Resolve sources here and evaluate
// arguments and guards synchronously, so neither can hide an inline `.await`.
macro_rules! select {
    ($($pat:pat = $source:ident($($arg:expr),* $(,)?) $(, if $guard:expr)? => $body:block)+) => {
        tokio::select! {
            $($pat = wait::select!(@$source($(wait::sync(|| $arg)),*))
                $(, if wait::sync(|| $guard))? => $body,)*
        }
    };
    (@task($slot:expr)) => (crate::reactive::Task::take($slot));
    (@blank_release($overview:expr, $current:expr)) => (
        crate::app::agents_overview::OverviewThreads::wait_for_blank_release($overview, $current)
    );
    (@rows($rows:expr)) => (crate::app::cloud_rows::CloudRows::next($rows));
    (@terminal($stream:expr, $draw:expr)) => (crate::tui::TuiEventStream::next_event($stream, $draw));
    (@ctrl_c($listener:expr)) => (async { $listener.as_mut()?.recv().await });
    (@backend($($arg:expr),*)) => (crate::app::backend_sessions::BackendSessions::next_update($($arg),*));
    (@ready()) => (std::future::ready(()));
    (@drain($pending:expr)) => (std::future::ready::<Option<crate::app::ThreadTransition>>($pending));
    (@sleep_until($at:expr)) => (tokio::time::sleep_until($at));
    (@deadline($at:expr)) => (async { Some(tokio::time::sleep_until($at?.into()).await) });
    (@tick($timer:expr)) => (async { Some(tokio::time::Interval::tick($timer?).await) });
    (@saved_chat($slot:expr)) => (async { crate::terminal_resume::Reporter::check_save($slot?).await });
    (@joined($slot:expr)) => (async {
        let handle: &mut tokio::task::JoinHandle<_> = $slot.as_mut()?;
        Some(handle.await)
    });
    (@resume($slot:expr)) => (async {
        let resume: &mut crate::app::resume_preparation::CloudResume = $slot.as_mut()?;
        Some((&mut resume.task).await)
    });
    (@idle($status:expr)) => (async {
        match $status {
            Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(_, task)) => task.await.ok(),
            _ => std::future::pending().await,
        }
    });
    (@mailbox($openings:expr, $events:expr, $deferred:expr)) => (async {
        if $deferred {
            Some(None)
        } else {
            crate::app::sidebar_loading::Openings::next_event($openings, $events).await.map(Some)
        }
    });
    (@discovery($($arg:expr),*)) => (crate::app::backend_sessions::next_discovered_cloud($($arg),*));
    ($($other:tt)*) => (compile_error!("Spawn requests with Task::spawn and select on Some(reply) = task(&mut slot)"));
}
pub(super) use select;

pub(super) fn sync<T>(f: impl FnOnce() -> T) -> T {
    f()
}
