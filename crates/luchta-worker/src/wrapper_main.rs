use std::future::Future;

/// Runs a wrapper binary's async entry point on a current-thread runtime and
/// exits the process with the code it returns.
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
