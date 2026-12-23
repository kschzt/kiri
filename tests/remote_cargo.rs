//! Live check of `kiri-re` against a real worker. Ignored without a service:
//! KIRI_RE_ENDPOINT=http://127.0.0.1:PORT KIRI_RE_TOOLCHAIN=/opt/rust \
//!   cargo test --features remote-execution --test remote_cargo -- --ignored
#![cfg(target_os = "linux")]
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const FILES: &[(&str, &str)] = &[
    ("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"app\", \"macros\", \"native\", \"build_script_x\", \"mixed\"]\n"),
    ("macros/Cargo.toml", "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n"),
    ("macros/src/lib.rs", "use proc_macro::TokenStream;\n#[proc_macro]\npub fn seven(_: TokenStream) -> TokenStream { \"7\".parse().unwrap() }\n"),
    ("native/Cargo.toml", "[package]\nname = \"native\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlinks = \"native\"\nbuild = \"generate.rs\"\n[dependencies]\nmacros = { path = \"../macros\" }\nbuild_script_x = { path = \"../build_script_x\" }\n"),
    ("native/value.c", "#include \"value.h\"\nint native_value(void) { return VALUE; }\n"),
    ("native/value.h", "#define VALUE 40\n"),
    ("native/generate.rs", r#"use std::{env, path::Path, process::Command};
fn run(c: &mut Command) { assert!(c.status().unwrap().success()); }
fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let object = Path::new(&out).join("value.o");
    run(Command::new("cc").args(["-c", "value.c", "-o"]).arg(&object));
    run(Command::new("ar").arg("crs").arg(Path::new(&out).join("libvalue.a")).arg(&object));
    std::fs::create_dir_all(Path::new(&out).join("include")).unwrap();
    std::fs::copy("value.h", Path::new(&out).join("include/value.h")).unwrap();
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=static=value");
    println!("cargo:include={out}/include");
    println!("cargo:rerun-if-changed=value.c");
}
"#),
    ("native/src/lib.rs", "extern \"C\" { fn native_value() -> i32; }\npub fn value() -> i32 { unsafe { native_value() } }\npub fn seven() -> i32 { macros::seven!() + build_script_x::zero() }\n"),
    // Cargo gives a library with an extra C crate type no metadata file and no hash suffix.
    ("mixed/Cargo.toml", "[package]\nname = \"mixed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\ncrate-type = [\"lib\", \"cdylib\", \"staticlib\"]\n"),
    ("mixed/src/lib.rs", "pub fn zero() -> i32 { 0 }\n"),
    ("build_script_x/Cargo.toml", "[package]\nname = \"build_script_x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmixed = { path = \"../mixed\" }\n"),
    ("build_script_x/src/lib.rs", "pub fn zero() -> i32 { mixed::zero() }\n"),
    ("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nnative = { path = \"../native\" }\n[[bin]]\nname = \"build_script_like\"\npath = \"src/main.rs\"\n"),
    ("app/build.rs", r#"use std::{env, fs, path::Path};
fn main() {
    println!("cargo:rerun-if-env-changed=APP_FLAVOR");
    let flavor = env::var("APP_FLAVOR").unwrap_or("plain".into());
    let header = Path::new(&env::var("DEP_NATIVE_INCLUDE").unwrap()).join("value.h");
    let header = fs::read_to_string(header).unwrap();
    let out = env::var("OUT_DIR").unwrap();
    let text = format!("pub const FLAVOR: &str = {flavor:?};\npub const HEADER: &str = {header:?};\n");
    fs::write(Path::new(&out).join("generated.rs"), text).unwrap();
}
"#),
    ("app/src/main.rs", r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));
fn main() {
    println!("{} {} {} {} {}", native::value() + native::seven(), FLAVOR, HEADER.trim(),
        option_env!("APP_LABEL").unwrap_or("unlabelled"), file!());
}
#[test] fn adds() { assert_eq!(native::value() + native::seven(), 47); }
"#),
];

fn tool(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Project {
    dir: tempfile::TempDir,
    salt: String,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in FILES {
            let path = dir.path().join("src").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        // The client can ask its compiler questions, but any attempt to build or link fails.
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let sysroot = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let sysroot = String::from_utf8(sysroot.stdout).unwrap();
        let real = Path::new(sysroot.trim()).join("bin");
        let log = dir.path().join("local-rustc");
        tool(
            &bin.join("rustc"),
            &format!("#!/bin/sh\necho \"$*\" >>{}\ncase \"$*\" in -vV*|-*--print*) exec {}/rustc \"$@\";; esac\nexit 99\n", log.display(), real.display()),
        );
        std::os::unix::fs::symlink(real.join("cargo"), bin.join("cargo")).unwrap();
        for name in ["cc", "gcc", "clang", "ld", "ar"] {
            tool(
                &bin.join(name),
                &format!("#!/bin/sh\necho {name} >>{}\nexit 99\n", log.display()),
            );
        }
        let salt = format!("test-{}", dir.path().display());
        Self { dir, salt }
    }
    fn cargo(&self, args: &[&str], env: &[(&str, &str)]) -> (String, Vec<serde_json::Value>) {
        let bin = self.dir.path().join("bin");
        let out = Command::new(env!("CARGO_BIN_EXE_kiri-re"))
            .arg("cargo")
            .args(args)
            .arg("--offline")
            .current_dir(self.dir.path().join("src"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("KIRI_RE_SALT", &self.salt)
            .env_remove("CARGO")
            .env_remove("RUSTC")
            .env_remove("CARGO_TARGET_DIR")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{text}");
        let log = self.target().join(".kiri/log.jsonl");
        let log = fs::read_to_string(log).unwrap_or_default();
        let rows = log.lines().map(|l| serde_json::from_str(l).unwrap());
        (text, rows.collect())
    }
    fn target(&self) -> std::path::PathBuf {
        self.dir.path().join("src/target/kiri-re")
    }
    fn app(&self) -> String {
        let out = Command::new(self.target().join("debug/build_script_like")).output();
        String::from_utf8(out.unwrap().stdout).unwrap()
    }
}

#[test]
#[ignore = "needs KIRI_RE_ENDPOINT and KIRI_RE_TOOLCHAIN"]
fn macros_native_libraries_scripts_and_links_build_without_a_local_compiler() {
    let p = Project::new();
    let (text, rows) = p.cargo(&["build"], &[]);
    assert_eq!(
        p.app(),
        "47 plain #define VALUE 40 unlabelled app/src/main.rs\n"
    );
    let ran = |kind: &str| rows.iter().filter(|r| r["kind"] == kind).count();
    // macros, mixed, build_script_x, native, app, and two build scripts, each compiled once and each script run once.
    assert_eq!((ran("rustc"), ran("script")), (7, 2), "{text}");
    assert!(rows.iter().all(|r| r["cached"] == false && r["exit"] == 0));

    let (_, rows) = p.cargo(&["build"], &[]);
    assert!(
        rows.is_empty(),
        "an unchanged target must stay fresh: {rows:?}"
    );

    // Inputs Cargo does not pass explicitly must still reach the action.
    let flavored = [("APP_FLAVOR", "mint"), ("APP_LABEL", "tag")];
    p.cargo(&["build"], &flavored);
    assert_eq!(p.app(), "47 mint #define VALUE 40 tag app/src/main.rs\n");

    // A header edit must rebuild through the native archive into the final link.
    fs::write(
        p.dir.path().join("src/native/value.h"),
        "#define VALUE 41\n",
    )
    .unwrap();
    fs::write(
        p.dir.path().join("src/native/value.c"),
        "#include \"value.h\"\nint native_value(void) { return VALUE; } /* edited */\n",
    )
    .unwrap();
    p.cargo(&["build"], &[]);
    assert_eq!(
        p.app(),
        "48 plain #define VALUE 41 unlabelled app/src/main.rs\n"
    );

    p.cargo(&["test", "--no-run", "--workspace"], &[]);

    // A linker outside the project reaches the worker with the files beside it.
    let tools = p.dir.path().join("tools");
    fs::create_dir(&tools).unwrap();
    fs::write(tools.join("flags"), "-Wl,--defsym=from_custom_linker=1").unwrap();
    let linker = tools.join("custom-gcc");
    tool(
        &linker,
        "#!/bin/sh\nexec cc $(cat \"$(dirname \"$0\")/flags\") \"$@\"\n",
    );
    let linker = linker.to_str().unwrap();
    let env = [
        ("KIRI_RE_INPUTS", tools.to_str().unwrap()),
        ("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", linker),
        ("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", linker),
    ];
    p.cargo(&["build"], &env);
    let app = fs::read(p.target().join("debug/build_script_like")).unwrap();
    let symbol = b"from_custom_linker";
    assert!(app.windows(symbol.len()).any(|w| w == symbol));

    let local = fs::read_to_string(p.dir.path().join("local-rustc")).unwrap();
    assert!(
        local
            .lines()
            .all(|l| l.starts_with("-vV") || l.contains("--print")),
        "the client started a compiler or linker:\n{local}"
    );
}

#[test]
#[ignore = "needs KIRI_RE_ENDPOINT and KIRI_RE_TOOLCHAIN"]
fn an_empty_target_is_served_from_the_action_cache_and_a_compile_error_is_reported() {
    let p = Project::new();
    p.cargo(&["build"], &[]);
    fs::remove_dir_all(p.target()).unwrap();
    let (_, rows) = p.cargo(&["build"], &[]);
    assert_eq!(rows.iter().filter(|r| r["cached"] == true).count(), 9);
    assert_eq!(rows.len(), 9);
    assert!(p.app().starts_with("47 "));

    fs::write(p.dir.path().join("src/macros/src/lib.rs"), "broken").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kiri-re"))
        .args(["cargo", "build", "--offline"])
        .current_dir(p.dir.path().join("src"))
        .env("KIRI_RE_SALT", &p.salt)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(text.contains("--> macros/src/lib.rs:1:1"), "{text}");
}
