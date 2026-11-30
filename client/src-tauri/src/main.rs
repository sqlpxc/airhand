// 发布版不显示控制台窗口
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    {
        let mut args = std::env::args_os().skip(1);
        let action = args.next();
        let performance = action.as_deref() == Some(std::ffi::OsStr::new("--benchmark-nvidia-120"));
        if performance || action.as_deref() == Some(std::ffi::OsStr::new("--test-nvidia")) {
            let Some(dir) = args.next() else {
                std::process::exit(2);
            };
            tracing_subscriber::fmt()
                .with_env_filter("info")
                .with_ansi(false)
                .init();
            let result = if performance {
                airhand_lib::host::encoder::nvidia_performance_test(std::path::Path::new(&dir))
            } else {
                airhand_lib::host::encoder::nvidia_self_test(std::path::Path::new(&dir))
            };
            let code = match result {
                Ok(()) => 0,
                Err(_) => 1,
            };
            std::process::exit(code);
        }
    }
    airhand_lib::run();
}
