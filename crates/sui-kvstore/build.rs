// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(disk_cache_serve)");
    // Serving needs Unix FileExt and a target where rustix exposes fallocate.
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if std::env::var_os("CARGO_CFG_UNIX").is_some()
        && !matches!(
            os.as_str(),
            "netbsd" | "openbsd" | "dragonfly" | "espidf" | "horizon" | "nto" | "redox" | "vita"
        )
    {
        println!("cargo::rustc-cfg=disk_cache_serve");
    }
}
