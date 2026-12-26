#[path="src/site_build.rs"]
mod site;
#[path="../../scripts/icon.rs"]
mod icon;
use std::{fs, path::Path};
use sha2::{Digest, Sha256};
use syn::visit::{self, Visit};

// The contract generator accepts a small, pure subset of Rust. Inspect the
// actual syntax tree too, so unparsed items cannot disappear from coverage.
struct DecisionSyntax;
impl<'a> Visit<'a> for DecisionSyntax {
    fn visit_attribute(&mut self, _: &'a syn::Attribute) {
        panic!("attributes are not permitted on verified decisions");
    }
    fn visit_stmt(&mut self, stmt: &'a syn::Stmt) {
        assert!(matches!(stmt, syn::Stmt::Local(_) | syn::Stmt::Expr(..)));
        visit::visit_stmt(self, stmt);
    }
    fn visit_expr(&mut self, expr: &'a syn::Expr) {
        use syn::Expr::*;
        assert!(
            matches!(
                expr,
                Binary(_) | Block(_) | If(_) | Lit(_) | Paren(_) | Path(_) | Unary(_)
            ),
            "verified decisions only admit pure expressions"
        );
        visit::visit_expr(self, expr);
    }
    fn visit_type(&mut self, ty: &'a syn::Type) {
        assert!(matches!(ty, syn::Type::Path(p) if p.qself.is_none() &&
            ["bool", "u8", "u32", "u64"].iter().any(|name| p.path.is_ident(name))));
        visit::visit_type(self, ty);
    }
    fn visit_macro(&mut self, _: &'a syn::Macro) {
        panic!("macros are not permitted in verified decisions");
    }
}

fn rules_id(build: &str) -> String {
    let entry = syn::parse_file(&std::fs::read_to_string("src/main.rs").unwrap()).unwrap();
    let mut modules = entry.items.iter().filter_map(|i| match i {
        syn::Item::Mod(m) if m.ident == "rules" => Some(m),
        _ => None,
    });
    let module = modules.next().expect("missing rules module");
    assert!(modules.next().is_none() && module.content.is_none() && module.attrs.is_empty());
    let source = std::fs::read_to_string("src/rules.rs").unwrap();
    let file = syn::parse_file(&source).unwrap();
    assert!(file.shebang.is_none());
    DecisionSyntax.visit_file(&file);
    let mut names = std::collections::BTreeSet::new();
    for item in file.items {
        let syn::Item::Fn(f) = item else {
            panic!("only pure functions in rules.rs")
        };
        let s = f.sig;
        assert!(
            matches!(f.vis, syn::Visibility::Public(_))
                && s.constness.is_none()
                && s.asyncness.is_none()
                && s.unsafety.is_none()
                && s.abi.is_none()
                && s.generics.params.is_empty()
                && s.generics.where_clause.is_none()
        );
        assert!(names.insert(s.ident.to_string()), "duplicate rule");
    }
    let mut digest = Sha256::new();
    digest.update(source.as_bytes());
    digest.update([0]);
    digest.update(names.into_iter().collect::<Vec<_>>().join(","));
    digest.update([0]);
    digest.update(build);
    format!("Connect-Rules-v1-{:x}", digest.finalize())
}

// Short self-generated PCM notifications. No external media assets at runtime.
fn wave(file: &Path, frequency: f64) {
    const SAMPLES: u32 = 3200;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + SAMPLES * 2).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]);
    wav.extend(32000u32.to_le_bytes());
    wav.extend(64000u32.to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend((SAMPLES * 2).to_le_bytes());
    for i in 0..SAMPLES {
        let t = i as f64 / SAMPLES as f64;
        let envelope = (t * 40.0).min(1.0) * (1.0 - t).powi(3);
        let phase = std::f64::consts::TAU * frequency * 0.1 * (t + t*t*0.11);
        wav.extend(((phase.sin() * envelope * 4500.) as i16).to_le_bytes());
    }
    fs::write(file, wav).unwrap();
}

fn main() {
    site::generate();
    icon::generate();

    for file in [
        "src/main.rs",
        "src/rules.rs",
        "native",
        "assets",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    println!("cargo:rerun-if-changed=../../build/wintun-sdk/wintun/include/wintun.h");
    println!("cargo:rerun-if-env-changed=CONNECT_BUILD");
    let build = std::env::var("CONNECT_BUILD").unwrap_or_else(|_| "2".into());
    println!("cargo:rustc-env=CONNECT_BUILD={build}");
    println!("cargo:rustc-env=CONNECT_RULES_ID={}", rules_id(&build));
    assert!(cfg!(windows), "Build the desktop client on Windows");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    wave(&out.join("bubble.wav"), 660.);
    wave(&out.join("sent.wav"), 880.);
    let sdk = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let fxc = std::fs::read_dir(sdk)
        .unwrap()
        .flatten()
        .map(|e| e.path().join(r"x64\fxc.exe"))
        .filter(|p| p.exists())
        .max()
        .expect("Windows SDK fxc");
    let qa = std::env::var_os("CARGO_FEATURE_DIAGNOSTICS").is_some();
    for entry in ["vs", "luma", "chroma", "display", "bars"]
        .into_iter()
        .chain(qa.then_some("display34"))
        .chain(qa.then_some("display41"))
    {
        let result = std::process::Command::new(&fxc)
            .args([
                "/nologo",
                "/O3",
                "/T",
                if entry == "vs" { "vs_5_0" } else { "ps_5_0" },
                "/E",
                entry,
                "/Vn",
                &format!("cs_{entry}"),
                "/Fh",
            ])
            .arg(out.join(format!("{entry}.h")))
            .arg("native/pipeline.hlsl")
            .status()
            .expect("fxc");
        assert!(result.success(), "shader {entry}");
    }
    let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let static_crt = std::env::var("CARGO_CFG_TARGET_FEATURE")
        .unwrap_or_default()
        .split(',')
        .any(|f| f == "crt-static");
    let prefix = root
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(if static_crt {
            "build/static-media/prefix"
        } else {
            "build/media/prefix"
        });
    println!(
        "cargo:rerun-if-changed={}",
        prefix.join("lib/avcodec.lib").display()
    );
    println!(
        "cargo:rustc-link-search=native={}",
        prefix.join("lib").display()
    );
    let mut native = cc::Build::new();
    if qa {
        native.define("CONNECT_QA", None);
    }
    native
        .cpp(true)
        .include(out)
        .include(prefix.join("include"))
        .flag("/std:c++17")
        .flag("/EHsc")
        .flag("/utf-8")
        .flag("/permissive-")
        .flag("/Zc:__cplusplus")
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .include("../../build/wintun-sdk/wintun/include")
        .file("native/adapter.cpp")
        .file("native/physical.cpp")
        .file("native/nearby.cpp")
        .file("native/wifi_direct.cpp")
        .file("native/video.cpp")
        .file("native/windows.cpp")
        .file("native/pinyin.cpp")
        .file("native/sound.cpp")
        .compile("connect_video");
    for lib in [
        "avcodec",
        "avutil",
        "vpl",
        "advapi32",
        "setupapi",
        "cfgmgr32",
        "bcrypt",
        "d3d11",
        "dxgi",
        "uuid",
        "ole32",
        "oleaut32",
        "user32",
        "shell32",
        "iphlpapi",
        "ws2_32",
        "gdi32",
        "winmm",
        "avrt",
        "delayimp",
        "runtimeobject",
        "windowsapp",
        "comctl32",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
    if !static_crt {
        for lib in ["mfplat", "mf", "mfuuid", "strmiids", "wmcodecdspuuid"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
    for dll in ["d3d11", "dxgi"] {
        println!("cargo:rustc-link-arg-bin=Connect=/DELAYLOAD:{dll}.dll");
    }
    if std::path::Path::new("assets/connect.rc").is_file() {
        embed_resource::compile("assets/connect.rc", embed_resource::NONE)
            .manifest_required()
            .expect("resource");
    }
}
