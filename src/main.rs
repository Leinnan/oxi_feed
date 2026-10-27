//! `oxi_feed` server binary: serves the web reader and the Google Reader API
//! and refreshes feeds in the background until shut down.
//!
//! Startup failures print the error plus every underlying cause, so a
//! `journalctl -u oxi_feed` entry is enough to locate a misconfiguration.

use std::error::Error;

#[tokio::main]
async fn main() {
    install_panic_hook();
    oxi_feed::init_logging();
    if let Err(error) = oxi_feed::run().await {
        report_fatal(&error);
        std::process::exit(1);
    }
}

/// Prints the error and every underlying cause on its own line.
fn report_fatal(error: &oxi_feed::AppError) {
    eprintln!("oxi_feed failed to start: {error}");
    let mut source = Error::source(error);
    while let Some(cause) = source {
        eprintln!("  caused by: {cause}");
        source = cause.source();
    }
}

/// Replaces the default panic hook with a single clear stderr line, so
/// panics inside spawned tasks (the refresh worker) do not vanish silently.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|panic| {
        let location = panic.location().map_or_else(
            || "unknown location".to_string(),
            |location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            },
        );
        let message = panic
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("opaque panic payload");
        eprintln!("oxi_feed panicked at {location}: {message}");
    }));
}
