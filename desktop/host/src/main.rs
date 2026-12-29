//! Explicit foreground sharing. Never install a service or print credentials to logs.
fn main() -> anyhow::Result<()> {
    // These are the same narrowly-scoped pipe helpers used by the service
    // and the host's Windows integration tests. Never dispatch installer or
    // service-management switches from this foreground binary.
    #[cfg(windows)]
    if matches!(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(|s| s.to_str()),
        Some("--terminal" | "--capture-window")
    ) && let Some(code) = airhand_host::platform_command()
    {
        std::process::exit(code);
    }
    if !std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsStr::new("--serve")])
    {
        println!(
            "Airhand host {}. Foreground sharing: airhand-host --serve",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    anyhow::bail!("Use airhand --host for the macOS AppKit main loop.");
    #[cfg(not(target_os = "macos"))]
    airhand_host::console::run()
}
