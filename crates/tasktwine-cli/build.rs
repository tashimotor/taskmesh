use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=resources/Info.plist");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let manifest_dir = PathBuf::from(
            env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
        );
        let plist_path = manifest_dir.join("resources").join("Info.plist");
        let plist_str = plist_path
            .to_str()
            .expect("Info.plist path must be valid UTF-8");
        assert!(
            !plist_str.contains(','),
            "Info.plist path must not contain commas for -Wl,-sectcreate: {plist_str}"
        );
        println!(
            "cargo:rustc-link-arg-bin=tasktwine=-Wl,-sectcreate,__TEXT,__info_plist,{plist_str}"
        );
    }
}
