//! `coil package --target`: objects for every cross target, kit lookup and
//! checks, `coil targets`, and (with a kit at hand) a cross link with lld.

use std::path::{Path, PathBuf};
use std::process::Command;

const HELLO: &str = "use io::sync::println;\nfn main() { let _ = println(\"hello\"); }\n";

/// The targets another host links with a kit, and the object format and
/// architecture of each one's code.
const CROSS: &[(&str, Format)] = &[
    ("x86_64-unknown-linux-musl", Format::Elf(0x3e)),
    ("aarch64-unknown-linux-musl", Format::Elf(0xb7)),
    ("x86_64-apple-darwin", Format::MachO(0x0100_0007)),
    ("aarch64-apple-darwin", Format::MachO(0x0100_000c)),
    ("x86_64-pc-windows-gnu", Format::Coff(0x8664)),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    /// `e_machine`.
    Elf(u16),
    /// `cputype`.
    MachO(u32),
    /// The COFF header's `Machine`.
    Coff(u16),
}

/// The format and architecture of the relocatable object `bytes`.
fn object_format(bytes: &[u8]) -> Option<Format> {
    let u16le = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let u32le = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    if bytes.starts_with(b"\x7fELF") {
        return Some(Format::Elf(u16le(18)?));
    }
    if bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
        return Some(Format::MachO(u32le(4)?));
    }
    Some(Format::Coff(u16le(0)?))
}

fn coil() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)"))
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil_cross_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `coil` with no kit or lld from the machine: kits only from `targets`
/// (`COIL_TARGETS_DIR`), a home without `.coil`.
fn isolated(dir: &Path, targets: &Path) -> Command {
    let mut cmd = Command::new(coil());
    // The compiled runtime of each target is kept across tests.
    cmd.env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"));
    cmd.env("COIL_TARGETS_DIR", targets).env("HOME", dir).env("USERPROFILE", dir).env_remove("COIL_HOME").env_remove("CC");
    cmd
}

/// `coil package app.coil -o OUT ARGS` in `dir`, kits from `targets`.
fn package(dir: &Path, targets: &Path, out: &Path, args: &[&str]) -> std::process::Output {
    package_with(dir, targets, out, args, &[])
}

fn package_with(dir: &Path, targets: &Path, out: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let entry = dir.join("app.coil");
    std::fs::write(&entry, HELLO).unwrap();
    let mut cmd = isolated(dir, targets);
    cmd.arg("package");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.arg(&entry).arg("-o").arg(out).args(args).envs(env.iter().copied());
    cmd.output().expect("spawn coil package")
}

/// Every cross target's object comes out of any host in its own format and
/// for its own architecture, with no kit installed: only a link needs one.
#[test]
fn an_object_for_every_cross_target() {
    let dir = temp_dir("objects");
    let none = dir.join("no-kits");
    let json = String::from_utf8(isolated(&dir, &none).args(["targets", "--json"]).output().unwrap().stdout).unwrap();
    for (triple, want) in CROSS {
        let out = dir.join(format!("{triple}.o"));
        let o = package(&dir, &none, &out, &["--target", triple, "--emit", "obj"]);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "{triple}: {stderr}");
        assert!(stderr.contains(&format!("for {triple}")), "{stderr}");
        // The host's own triple links with `cc` and the runtime beside coil.
        if !json.contains(&format!("\"host\":\"{triple}\"")) {
            assert!(stderr.contains("install the target's kit"), "{stderr}");
        }
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(object_format(&bytes), Some(*want), "{triple}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `comptime if` decides for the package's `--target`, not for the host:
/// each target compiles only its own branch (the others name nothing).
#[test]
fn comptime_if_decides_for_the_package_target() {
    let dir = temp_dir("comptime_if");
    let none = dir.join("no-kits");
    let entry = dir.join("gated.coil");
    std::fs::write(
        &entry,
        "use target;\n\
         comptime if target::os() == \"windows\" && target::env() == \"gnu\" {\n    fn main() { windows_only(); }\n    fn windows_only() {}\n\
         } else if target::os() == \"macos\" && target::arch() == \"aarch64\" {\n    fn main() { mac_only(); }\n    fn mac_only() {}\n\
         } else {\n    fn main() { not_defined_anywhere(); }\n}\n",
    )
    .unwrap();
    for (triple, ok) in [("x86_64-pc-windows-gnu", true), ("aarch64-apple-darwin", true), ("x86_64-unknown-linux-musl", false)] {
        let out = dir.join(format!("{triple}.o"));
        let o = isolated(&dir, &none)
            .arg("package")
            .arg(&entry)
            .arg("-o")
            .arg(&out)
            .args(["--target", triple, "--emit", "obj"])
            .output()
            .expect("spawn coil package");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.success(), ok, "{triple}: {stderr}");
        if !ok {
            assert!(stderr.contains("not_defined_anywhere"), "{triple}: {stderr}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A link for another target without its kit says where kits are looked
/// for and how to get one; `--no-aot` needs the kit's runner the same way.
#[test]
fn a_link_without_a_kit_says_where_to_get_one() {
    let dir = temp_dir("no_kit");
    let none = dir.join("no-kits");
    let json = String::from_utf8(isolated(&dir, &none).args(["targets", "--json"]).output().unwrap().stdout).unwrap();
    // Another target than the host's.
    let triple = if json.contains("\"host\":\"aarch64-apple-darwin\"") { "x86_64-pc-windows-gnu" } else { "aarch64-apple-darwin" };
    for extra in [&[][..], &["--no-aot"], &["--runtime", "rust"], &["--runtime", "rust", "--emit", "lib"]] {
        let args = [&["--target", triple][..], extra].concat();
        let o = package(&dir, &none, &dir.join("app"), &args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{extra:?}");
        assert!(stderr.contains(triple) && stderr.contains(&none.display().to_string()), "{extra:?}: {stderr}");
    }
    // A library that holds its runtime needs a kit only for the host's link.
    // The host's `ar` stores any object, where `llvm-ar` is not installed.
    let o = package_with(&dir, &none, &dir.join("libapp.a"), &["--target", triple, "--emit", "lib"], &[("AR", "ar")]);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && stderr.contains("install the target's kit"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// glibc Linux and MSVC build only on a host of their own; `native` is no
/// CPU of another target; an unknown triple lists the known ones.
#[test]
fn targets_that_do_not_cross_build_are_refused() {
    let dir = temp_dir("refused");
    let none = dir.join("no-kits");
    let host = String::from_utf8(isolated(&dir, &none).args(["targets", "--json"]).output().unwrap().stdout).unwrap();
    for triple in ["x86_64-pc-windows-msvc", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"] {
        if host.contains(&format!("\"host\":\"{triple}\"")) {
            continue;
        }
        for runtime in ["coil", "rust"] {
            let o = package(&dir, &none, &dir.join("app"), &["--target", triple, "--runtime", runtime]);
            let stderr = String::from_utf8_lossy(&o.stderr);
            assert!(!o.status.success() && stderr.contains("builds only on"), "{triple}: {stderr}");
        }
    }
    let other = if host.contains("\"host\":\"aarch64-") { "x86_64-pc-windows-gnu" } else { "aarch64-apple-darwin" };
    let o = package(&dir, &none, &dir.join("app.o"), &["--target", other, "--emit", "obj", "--target-cpu", "native"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--target-cpu native"));
    let o = package(&dir, &none, &dir.join("app"), &["--target", "sparc-sun-solaris"]);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && stderr.contains("x86_64-pc-windows-gnu"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_kit(root: &Path, triple: &str, flavor: &str, build_id: &str, files: &[&str]) -> PathBuf {
    let kit = root.join(triple);
    std::fs::create_dir_all(&kit).unwrap();
    for f in files {
        std::fs::write(kit.join(f), b"").unwrap();
    }
    let libs: Vec<String> = files.iter().map(|f| format!("\"{f}\"")).collect();
    std::fs::write(
        kit.join("kit.toml"),
        format!("format = 1\ntriple = \"{triple}\"\ncoil_build_id = \"{build_id}\"\nlld_flavor = \"{flavor}\"\npre = []\nlibs = [{}]\npost = []\nsystem = []\n", libs.join(", ")),
    )
    .unwrap();
    kit
}

/// A kit made for another build of coil is refused (its runtime would not
/// match the code), and `coil targets` says so; `--json` is what spool
/// reads.
#[test]
fn a_kit_from_another_coil_is_refused() {
    let dir = temp_dir("stale_kit");
    let kits = dir.join("kits");
    let triple = "x86_64-unknown-linux-musl";
    write_kit(&kits, triple, "elf", "0.0.0-another-build", &["libcoil.a"]);
    let o = package(&dir, &kits, &dir.join("app"), &["--target", triple]);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && stderr.contains("another coil"), "{stderr}");

    let build_id = String::from_utf8(isolated(&dir, &kits).args(["targets", "--build-id"]).output().unwrap().stdout).unwrap();
    let build_id = build_id.trim();
    assert!(!build_id.is_empty());
    let json = String::from_utf8(isolated(&dir, &kits).args(["targets", "--json"]).output().unwrap().stdout).unwrap();
    assert!(json.starts_with(&format!("{{\"build_id\":\"{build_id}\",\"host\":")), "{json}");
    for (t, _) in CROSS {
        assert!(json.contains(&format!("{{\"triple\":\"{t}\",")), "{t}: {json}");
    }
    let kit_dir = kits.join(triple).display().to_string().replace('\\', "\\\\");
    assert!(json.contains(&format!("{{\"triple\":\"{triple}\",\"dir\":\"{kit_dir}\",\"ok\":false,\"reason\":")), "{json}");

    write_kit(&kits, triple, "elf", build_id, &["libcoil.a"]);
    let json = String::from_utf8(isolated(&dir, &kits).args(["targets", "--json"]).output().unwrap().stdout).unwrap();
    assert!(json.contains(&format!("{{\"triple\":\"{triple}\",\"dir\":\"{kit_dir}\",\"ok\":true,\"reason\":\"\"}}")), "{json}");
    let listing = String::from_utf8(isolated(&dir, &kits).arg("targets").output().unwrap().stdout).unwrap();
    assert!(listing.contains(triple) && listing.contains(&kits.join(triple).display().to_string()), "{listing}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With a real kit at hand (`COIL_TEST_TARGETS_DIR`, as the cross CI job
/// unpacks the release kits), each target it has links with lld; a musl
/// executable on Linux x86-64 also runs. Without kits there is nothing to
/// link against, and the test says so.
#[test]
fn a_kit_links_an_executable_with_lld() {
    let Some(kits) = std::env::var_os("COIL_TEST_TARGETS_DIR").map(PathBuf::from) else {
        eprintln!("skipped: set COIL_TEST_TARGETS_DIR to a directory of target kits");
        return;
    };
    let dir = temp_dir("kit_link");
    let mut linked = 0;
    for (triple, _) in CROSS {
        if !kits.join(triple).join("kit.toml").is_file() {
            continue;
        }
        let exe = dir.join(format!("app-{triple}"));
        let mut cmd = Command::new(coil());
        cmd.env("COIL_TARGETS_DIR", &kits).arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        std::fs::write(dir.join("app.coil"), HELLO).unwrap();
        let o = cmd.arg(dir.join("app.coil")).arg("-o").arg(&exe).args(["--target", triple]).output().unwrap();
        assert!(o.status.success(), "{triple}: {}", String::from_utf8_lossy(&o.stderr));
        linked += 1;
        if *triple == "x86_64-unknown-linux-musl" && cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            let run = Command::new(&exe).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n", "{}", String::from_utf8_lossy(&run.stderr));
        }
    }
    eprintln!("linked for {linked} targets");
    let _ = std::fs::remove_dir_all(&dir);
}
