#![no_std]
#![no_main]

#[cfg(any(
    feature = "diag-watchdog-fans",
    feature = "rate-control",
    feature = "rate-4m",
    feature = "rate-8m",
))]
compile_error!("Build the diagnostic binary to use experimental bench features.");

mod runtime;
