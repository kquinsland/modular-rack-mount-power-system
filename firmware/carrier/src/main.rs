#![no_std]
#![no_main]

#[cfg(any(
    feature = "diag-watchdog-running",
    feature = "diag-watchdog-trial",
    feature = "diag-startup-trace",
    feature = "diag-policy-9v",
    feature = "rate-control",
    feature = "rate-4m",
    feature = "rate-8m",
))]
compile_error!("Build the diagnostic binary to use experimental bench features.");

mod runtime;
