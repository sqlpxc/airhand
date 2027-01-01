fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let mouse = "src/gaming/macos.m";
        let dualsense = "src/gaming/dualsense/macos.m";
        println!("cargo:rerun-if-changed={dualsense}");
        let pads = "src/gaming/gamepads/macos.m";
        let hotkeys = "src/input/hotkeys.m";
        println!("cargo:rerun-if-changed={mouse}");
        println!("cargo:rerun-if-changed={pads}");
        println!("cargo:rerun-if-changed={hotkeys}");
        cc::Build::new()
            .std("gnu11")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .file(mouse)
            .file(pads)
            .file(dualsense)
            .file(hotkeys)
            .compile("airhand_gaming");
        for framework in [
            "AppKit",
            "CoreAudio",
            "AudioUnit",
            "AudioToolbox",
            "AVFoundation",
            "IOKit",
            "CoreGraphics",
            "GameController",
            "CoreHaptics",
            "Carbon",
            "ApplicationServices",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../assets/icons/icon.ico");
        println!("cargo:rerun-if-changed=airhand.rc");
        let version = env!("CARGO_PKG_VERSION");
        let numbers = format!(
            "{},{},{},0",
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH")
        );
        embed_resource::compile(
            "airhand.rc",
            [
                format!("AIRHAND_VERSION=\"{version}\""),
                format!("AIRHAND_VERSION_NUM={numbers}"),
            ],
        )
        .manifest_required()
        .expect("compile Airhand icon and version resources");
    }
    // Windows N/KN without Media Feature Pack still has the OpenH264 path.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // In unoptimized builds GPUI's nested flyout layout and Windows
        // accessibility callbacks can share the same 1 MiB entry stack.
        if std::env::var("OPT_LEVEL").as_deref() == Ok("0") {
            println!("cargo:rustc-link-arg-bin=airhand=/STACK:8388608");
        }
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfplat.dll");
        println!("cargo:rustc-link-arg=/DELAYLOAD:mf.dll");
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfreadwrite.dll");
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        println!("cargo:rustc-link-lib=delayimp");
    }
}
