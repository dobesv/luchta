use std::future::Future;

/// Runs a wrapper binary's async entry point on a current-thread runtime and
/// exits the process with the code it returns.
///
/// On Unix, SIGTERM or SIGINT stops the delegates too: the signal is passed on
/// to their process groups, and what doesn't stop in time is killed. The process
/// then exits with 128 plus the signal number.
///
/// Tokio reads stdin on a blocking thread and that read can't be cancelled, so
/// dropping the runtime waits until stdin yields data or closes. A wrapper that
/// fails while its caller keeps stdin open (the engine does, while it waits for
/// a reply) would then never exit. Shutting the runtime down in the background
/// still drops the outstanding tasks but doesn't wait for blocking threads.
// qual:allow(test_quality, untested) reason: "exits the process; each wrapper's stdin_open test runs it as a subprocess"
pub fn run_wrapper_main(main: impl Future<Output = i32>) -> ! {
    let exit_code = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            #[cfg(unix)]
            let main = unix::run_until_stopped(main);
            let exit_code = runtime.block_on(main);
            runtime.shutdown_background();
            exit_code
        }
        Err(error) => {
            eprintln!("failed to build tokio runtime: {error}");
            1
        }
    };
    std::process::exit(exit_code)
}

#[cfg(unix)]
mod unix {
    use std::future::{pending, Future};
    use std::os::fd::AsRawFd;
    use std::pin::pin;
    use std::time::Duration;

    use tokio::signal::unix::{signal, Signal, SignalKind};
    use tokio::time::Instant;

    use crate::delegate_groups::{wrapper_depth, DELEGATE_GROUPS};

    /// Added to the signal number for the exit code, as shells do.
    const SIGNAL_EXIT_BASE: i32 = 128;

    /// How long before the stop signal a SIGCONT may arrive and still belong to
    /// it. The wrapper outside sends SIGCONT right after the stop signal, but the
    /// two can be reported in either order. An older one is unrelated, such as a
    /// debugger resuming the process.
    const URGENT_WINDOW: Duration = Duration::from_millis(250);

    struct Signals {
        terminate: Signal,
        interrupt: Signal,
        /// SIGCONT, see `DelegateGroups::stop`.
        urgent: Signal,
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Finished(i32),
        Stopped { signal: i32, urgent: bool },
    }

    // qual:allow(test_quality, untested) reason: "needs its own process; luchta-cli's worker_interrupt_integration runs it in every wrapper"
    pub(super) async fn run_until_stopped(main: impl Future<Output = i32>) -> i32 {
        match install_signals() {
            Ok(signals) => run_with_signals(main, signals).await,
            Err(error) => {
                eprintln!("failed to install signal handlers: {error}");
                1
            }
        }
    }

    fn install_signals() -> std::io::Result<Signals> {
        Ok(Signals {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            urgent: signal(SignalKind::from_raw(libc::SIGCONT))?,
        })
    }

    /// Points stdout and stderr at /dev/null. Whoever reads them may exit before
    /// the delegates have stopped. A failed write would then end `main`, and with
    /// it the reading of delegate output, or panic in `eprintln!` and take the
    /// wrapper down before it has killed what doesn't stop.
    // qual:allow(complexity, unsafe) reason: "std can't replace the process's own stdout and stderr"
    // qual:allow(test_quality, untested) reason: "needs its own process; luchta-cli's worker_interrupt_integration runs it in every wrapper"
    fn discard_output() {
        let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
            return;
        };
        for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // SAFETY: `null` is open, and nothing in the process owns `fd` in a
            // way that relies on what it refers to.
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }

    // qual:allow(test_quality, untested) reason: "needs its own process; luchta-cli's worker_interrupt_integration runs it in every wrapper"
    async fn run_with_signals(main: impl Future<Output = i32>, mut signals: Signals) -> i32 {
        let mut main = pin!(main);
        let (signal, already_urgent) = match next_event(&mut main, &mut signals).await {
            Event::Finished(exit_code) => return exit_code,
            Event::Stopped { signal, urgent } => (signal, urgent),
        };

        discard_output();
        let depth = wrapper_depth();
        // The outermost wrapper hears from luchta itself, which only signals
        // when it won't wait any longer.
        let urgent = async {
            if depth > 0 && !already_urgent {
                signals.urgent.recv().await;
            }
        };
        // `main` keeps running so that the delegates' output is still read: a
        // worker blocked on a full pipe couldn't clean up.
        let keep_running = async {
            main.await;
            pending::<()>().await;
        };
        tokio::select! {
            () = DELEGATE_GROUPS.stop(signal, depth, urgent) => {}
            () = keep_running => {}
        }
        SIGNAL_EXIT_BASE + signal
    }

    /// Runs `wrapper` until it finishes or a stop signal arrives. Takes every
    /// SIGCONT on the way, or an old one would make a later stop urgent.
    async fn next_event(wrapper: impl Future<Output = i32>, signals: &mut Signals) -> Event {
        let mut wrapper = pin!(wrapper);
        let mut continued: Option<Instant> = None;
        let signal = loop {
            tokio::select! {
                biased;
                _ = signals.terminate.recv() => break libc::SIGTERM,
                _ = signals.interrupt.recv() => break libc::SIGINT,
                _ = signals.urgent.recv() => continued = Some(Instant::now()),
                exit_code = &mut wrapper => return Event::Finished(exit_code),
            }
        };
        let urgent = continued.is_some_and(|at| at.elapsed() < URGENT_WINDOW);
        Event::Stopped { signal, urgent }
    }

    #[cfg(test)]
    mod tests {
        use luchta_test_support::require_nextest;
        use tokio::time::sleep;

        use super::*;

        fn raise(signal: i32) {
            // SAFETY: the test installed handlers for the signals it raises.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
        }

        /// SIGCONT, then SIGTERM after `gap`. The clock is paused, so `gap` is
        /// exact and the SIGCONT is reported on its own before it passes.
        async fn stop_after_sigcont(gap: Duration) -> Event {
            let mut signals = install_signals().expect("install handlers");
            let wrapper = async {
                raise(libc::SIGCONT);
                sleep(gap).await;
                raise(libc::SIGTERM);
                pending().await
            };
            next_event(wrapper, &mut signals).await
        }

        fn stopped(urgent: bool) -> Event {
            let signal = libc::SIGTERM;
            Event::Stopped { signal, urgent }
        }

        #[tokio::test(start_paused = true)]
        async fn old_sigcont_does_not_make_a_stop_urgent() {
            require_nextest();
            assert_eq!(stop_after_sigcont(URGENT_WINDOW).await, stopped(false));
        }

        #[tokio::test(start_paused = true)]
        async fn sigcont_reported_just_before_the_stop_makes_it_urgent() {
            require_nextest();
            let gap = Duration::from_millis(1);
            assert_eq!(stop_after_sigcont(gap).await, stopped(true));
        }

        #[tokio::test(start_paused = true)]
        async fn sigcont_that_arrives_with_the_stop_stays_available() {
            require_nextest();
            let mut signals = install_signals().expect("install handlers");
            raise(libc::SIGTERM);
            raise(libc::SIGCONT);
            let event = next_event(pending(), &mut signals).await;
            // Reported together, or one just before the other.
            if event == stopped(false) {
                tokio::time::timeout(Duration::from_secs(1), signals.urgent.recv())
                    .await
                    .expect("SIGCONT was lost");
            } else {
                assert_eq!(event, stopped(true));
            }
        }
    }
}
