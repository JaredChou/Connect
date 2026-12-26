//! The official build must stay unbound even if the developer has a private site.
#[path = "site_profile.rs"]
mod profile;
use profile::{MAX_PROFILE, Profile};
use std::{env, fs, io::Read, path::PathBuf};

pub fn generate() {
    println!("cargo:rerun-if-env-changed=CONNECT_PROFILE");
    println!("cargo:rerun-if-env-changed=CONNECT_PORTABLE");
    println!("cargo:rerun-if-changed=src/site_build.rs");
    println!("cargo:rerun-if-changed=src/site_profile.rs");
    let forced = match env::var_os("CONNECT_PORTABLE").as_deref() {
        Some(v) if v == "1" => true,
        Some(v) if v == "0" || v.is_empty() => false,
        None => false,
        _ => panic!("CONNECT_PORTABLE must be 0 or 1"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut embedded = Vec::new();
    if !forced {
        let custom = env::var_os("CONNECT_PROFILE").filter(|v| !v.is_empty());
        let path = match &custom {
            Some(s) => {
                let path = PathBuf::from(s);
                assert!(path.is_absolute(), "CONNECT_PROFILE must be absolute");
                path
            }
            None => PathBuf::from("../../build/site/client.json"),
        };
        println!("cargo:rerun-if-changed={}", path.display());
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && custom.is_none() => {}
            Err(e) => panic!("unable to open client.json: {e}"),
            Ok(meta) => {
                assert!(
                    meta.is_file() && !meta.is_symlink(),
                    "client.json must be a regular file"
                );
                let mut bytes = Vec::new();
                fs::File::open(path)
                    .unwrap()
                    .take(MAX_PROFILE as u64 + 1)
                    .read_to_end(&mut bytes)
                    .unwrap();
                embedded = Profile::parse(&bytes)
                    .expect("invalid client.json")
                    .encode();
                Profile::parse(&embedded).expect("embedded profile did not round-trip");
            }
        }
    }
    fs::write(out.join("node_site.bin"), &embedded).unwrap();
    // Empty bytes are the only representation of an unbound build.
    println!(
        "cargo:rustc-env=CONNECT_SITE_MODE={}",
        if embedded.is_empty() {
            "portable"
        } else {
            "embedded"
        }
    );
}
