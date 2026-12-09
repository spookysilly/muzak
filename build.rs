fn main() {
    #[cfg(target_os = "macos")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
            return;
        }

        println!("cargo:rerun-if-changed=src/audio/spatial_macos.m");
        println!("cargo:rerun-if-changed=src/audio/routing_arbiter_macos.m");
        println!("cargo:rerun-if-changed=src/audio/webkit_player_macos.m");

        cc::Build::new()
            .file("src/audio/spatial_macos.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .flag("-Wextra")
            .compile("muzak_spatial_macos");

        cc::Build::new()
            .file("src/audio/routing_arbiter_macos.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .flag("-Wextra")
            .flag("-Werror")
            .compile("muzak_routing_arbiter_macos");

        cc::Build::new()
            .file("src/audio/webkit_player_macos.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .flag("-Wextra")
            .flag("-Werror")
            .compile("muzak_webkit_player_macos");

        println!("cargo:rustc-link-lib=framework=AVFAudio");
        println!("cargo:rustc-link-lib=framework=AVFoundation");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=AudioToolbox");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=WebKit");
        println!("cargo:rustc-link-lib=framework=AppKit");
    }
}
