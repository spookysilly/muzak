fn main() {
    println!("cargo::rustc-check-cfg=cfg(muzak_linux_webkit)");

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

    #[cfg(target_os = "linux")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
            return;
        }

        println!("cargo:rerun-if-changed=src/audio/webkit_player_linux.c");
        println!("cargo:rerun-if-changed=src/audio/webkit_media_session_guard.js");
        println!("cargo:rerun-if-changed=src/audio/webkit_controller.js");

        let pkg_cflags = std::process::Command::new("pkg-config")
            .args(["--cflags", "webkit2gtk-4.1", "json-glib-1.0"])
            .output();
        let pkg_libs = std::process::Command::new("pkg-config")
            .args(["--libs", "webkit2gtk-4.1", "json-glib-1.0"])
            .output();

        let (Ok(cflags_out), Ok(libs_out)) = (pkg_cflags, pkg_libs) else {
            return;
        };
        if !cflags_out.status.success() || !libs_out.status.success() {
            return;
        }

        let cflags = String::from_utf8_lossy(&cflags_out.stdout);
        let libs = String::from_utf8_lossy(&libs_out.stdout);
        let layer_cflags_out = std::process::Command::new("pkg-config")
            .args(["--cflags", "gtk-layer-shell-0"])
            .output()
            .ok()
            .filter(|o| o.status.success());
        let layer_libs_out = std::process::Command::new("pkg-config")
            .args(["--libs", "gtk-layer-shell-0"])
            .output()
            .ok()
            .filter(|o| o.status.success());
        let has_layer_shell = layer_cflags_out.is_some() && layer_libs_out.is_some();

        let out_dir = std::path::PathBuf::from(
            std::env::var("OUT_DIR").expect("OUT_DIR set by cargo"),
        );
        let helper_out = out_dir.join("muzak-webkit-helper");
        let cc_bin = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());

        let mut cmd = std::process::Command::new(&cc_bin);
        cmd.args(["-O2", "-Wall", "-Wextra", "-Werror", "src/audio/webkit_player_linux.c"]);
        if has_layer_shell {
            cmd.arg("-DHAVE_GTK_LAYER_SHELL");
        }
        for flag in cflags.split_whitespace() {
            cmd.arg(flag);
        }
        if let Some(ref out) = layer_cflags_out {
            for flag in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                cmd.arg(flag);
            }
        }
        cmd.arg("-o").arg(&helper_out);
        for flag in libs.split_whitespace() {
            cmd.arg(flag);
        }
        if let Some(ref out) = layer_libs_out {
            for flag in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                cmd.arg(flag);
            }
        }
        cmd.arg("-lm");

        let status = cmd
            .status()
            .expect("failed to invoke C compiler for muzak-webkit-helper");
        assert!(
            status.success(),
            "failed to compile src/audio/webkit_player_linux.c"
        );

        // Also stage a copy right next to the target binary (target/<profile>/muzak-webkit-helper)
        // so sibling lookup works seamlessly when packaged or symlinked.
        if let Some(profile_dir) = out_dir
            .ancestors()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("build"))
            .and_then(|p| p.parent())
        {
            let _ = std::fs::copy(&helper_out, profile_dir.join("muzak-webkit-helper"));
        }

        println!("cargo:rustc-cfg=muzak_linux_webkit");
        println!(
            "cargo:rustc-env=MUZAK_WEBKIT_HELPER_PATH={}",
            helper_out.display()
        );
    }
}
