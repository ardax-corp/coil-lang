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

/// Android: its kit links a shared library (`--emit shared`), which is
/// what an app loads, and no executable.
const ANDROID: &[(&str, Format)] = &[("aarch64-linux-android", Format::Elf(0xb7)), ("x86_64-linux-android", Format::Elf(0x3e))];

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
    for (triple, want) in CROSS.iter().chain(ANDROID) {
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

/// A target described in a file (#3517) builds what its built-in twin
/// does, byte for byte: Linux on arm64, in a file and in a kit directory.
#[test]
fn a_target_file_builds_what_the_built_in_target_does() {
    let dir = temp_dir("target_file");
    let none = dir.join("no-kits");
    let file = "format = 1\nname = \"my-linux-arm64\"\narch = \"aarch64\"\nobject = \"elf\"\nc_abi = \"aapcs64\"\nos_name = \"linux\"\nenv = \"gnu\"\n";
    std::fs::write(dir.join("board.toml"), file).unwrap();
    let kit = dir.join("kits").join("my-linux-arm64");
    std::fs::create_dir_all(&kit).unwrap();
    std::fs::write(kit.join("target.toml"), file).unwrap();
    // A library of a foreign target takes `llvm-ar`, which a CI runner may
    // not have; a Linux host's `ar` writes the same ELF archive.
    let (emits, env): (&[&str], &[(&str, &str)]) = if cfg!(target_os = "linux") { (&["obj", "lib"], &[("AR", "ar")]) } else { (&["obj"], &[]) };
    for &emit in emits {
        let built_in = dir.join(format!("built-in.{emit}"));
        let o = package_with(&dir, &none, &built_in, &["--target", "aarch64-unknown-linux-gnu", "--emit", emit], env);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let board = dir.join("board.toml");
        for (spec, targets) in [(board.to_str().unwrap(), none.as_path()), ("my-linux-arm64", dir.join("kits").as_path())] {
            let out = dir.join(format!("described.{emit}"));
            let o = package_with(&dir, targets, &out, &["--target", spec, "--emit", emit], env);
            let stderr = String::from_utf8_lossy(&o.stderr);
            assert!(o.status.success(), "{spec}: {stderr}");
            assert!(stderr.contains("for my-linux-arm64") && stderr.contains("platform's own tools"), "{stderr}");
            assert!(std::fs::read(&built_in).unwrap() == std::fs::read(&out).unwrap(), "{spec} --emit {emit}: not the built-in target's bytes");
        }
    }
    // It writes nothing coil would have to link.
    let o = package(&dir, &none, &dir.join("app"), &["--target", dir.join("board.toml").to_str().unwrap()]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("`--emit obj` or `--emit lib`"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The number of sections the COFF object `bytes` declares.
fn coff_sections(bytes: &[u8]) -> usize {
    usize::from(u16::from_le_bytes([bytes[2], bytes[3]]))
}

/// A COFF header counts sections in 16 bits, so on Windows a program's
/// constants share theirs: with one each, a program with more than 65535
/// data objects got an object whose count had wrapped, and no linker read it.
#[test]
fn constants_take_no_coff_section_of_their_own() {
    const TRIPLE: &str = "x86_64-pc-windows-gnu";
    const STRINGS: usize = 300;
    let dir = temp_dir("coff_sections");
    let none = dir.join("no-kits");
    let sections = |strings: usize| {
        let mut src = String::from("use io::sync::println;\nfn main() {\n");
        for i in 0..strings {
            src.push_str(&format!("    let _ = println(\"constant number {i}\");\n"));
        }
        src.push_str("}\n");
        let entry = dir.join(format!("strings_{strings}.coil"));
        std::fs::write(&entry, src).unwrap();
        let out = dir.join(format!("strings_{strings}.o"));
        let mut cmd = isolated(&dir, &none);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(&out).args(["--target", TRIPLE, "--emit", "obj"]);
        let o = cmd.output().expect("spawn coil package");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        coff_sections(&std::fs::read(&out).unwrap())
    };
    let (few, many) = (sections(1), sections(STRINGS));
    assert!(many < few + STRINGS / 2, "{STRINGS} constants took {} more sections ({few} to {many})", many - few);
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

const LIBRARY: &str = "use io::sync::println;\nuse string::format;\nstatic let total: int = 0;\n\
                       extern fn update(int frame) -> int {\n    total = total + frame;\n    return total;\n}\n\
                       extern fn greet(string name) {\n    let _ = println(format(\"hello, %s\", name));\n}\n";

/// `--emit shared` for Android links with the kit and lld: an ELF shared
/// object for the architecture, its segments 16 KB aligned, exporting the
/// program's `extern fn`s and the embedding API and nothing of the runtime.
/// The kit's stub C libraries are left out here: a shared object may leave
/// its symbols to the device's. Needs `ld.lld` on `PATH`.
#[test]
fn an_android_kit_links_a_shared_library() {
    if !Command::new("ld.lld").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: no lld on PATH");
        return;
    }
    let dir = temp_dir("android_shared");
    let kits = dir.join("kits");
    let id = String::from_utf8(isolated(&dir, &kits).args(["targets", "--build-id"]).output().unwrap().stdout).unwrap();
    for (triple, want) in ANDROID {
        write_kit(&kits, triple, "elf", id.trim(), &[]);
        let entry = dir.join("game.coil");
        std::fs::write(&entry, LIBRARY).unwrap();
        let out = dir.join(format!("{triple}/libgame.so"));
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let mut cmd = isolated(&dir, &kits);
        cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default()).arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        let o = cmd.arg(&entry).arg("-o").arg(&out).args(["--target", triple, "--emit", "shared", "--strip-symbols", "all"]).output().unwrap();
        assert!(o.status.success(), "{triple}: {}", String::from_utf8_lossy(&o.stderr));
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(object_format(&bytes), Some(*want), "{triple}");
        let u16le = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
        let u32le = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let u64le = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        assert_eq!(u16le(16), 3, "{triple}: not ET_DYN");
        let (phoff, phentsize, phnum) = (u64le(32) as usize, u16le(54) as usize, u16le(56) as usize);
        let loads: Vec<u64> = (0..phnum).map(|i| phoff + i * phentsize).filter(|&at| u32le(at) == 1).map(|at| u64le(at + 48)).collect();
        assert!(!loads.is_empty() && loads.iter().all(|&a| a == 0x4000), "{triple}: PT_LOAD alignments {loads:x?}");
        let has = |name: &str| bytes.windows(name.len() + 2).any(|w| w[0] == 0 && &w[1..=name.len()] == name.as_bytes() && w[name.len() + 1] == 0);
        for name in ["update", "greet", "coil_runtime_new", "coil_last_error"] {
            assert!(has(name), "{triple}: `{name}` is not exported");
        }
        assert!(!has("coil_strategy_alloc"), "{triple}: the runtime's symbols are exported");
        assert!(std::fs::read_to_string(dir.join(format!("{triple}/game.h"))).unwrap().contains("int64_t update(int64_t);"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--emit shared` is an ELF library of the runtime written in Coil; an
/// Android kit links no executable.
#[test]
fn shared_libraries_and_android_executables_are_refused_where_they_cannot_link() {
    let dir = temp_dir("shared_refused");
    let kits = dir.join("kits");
    for (args, says) in [
        (&["--target", "x86_64-pc-windows-gnu", "--emit", "shared"][..], "Linux and Android"),
        (&["--target", "aarch64-apple-darwin", "--emit", "shared"][..], "Linux and Android"),
        (&["--target", "aarch64-linux-android", "--emit", "shared", "--runtime", "rust"][..], "--runtime rust"),
    ] {
        let o = package(&dir, &kits, &dir.join("libapp.so"), args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && stderr.contains(says), "{args:?}: {stderr}");
    }
    let id = String::from_utf8(isolated(&dir, &kits).args(["targets", "--build-id"]).output().unwrap().stdout).unwrap();
    write_kit(&kits, "aarch64-linux-android", "elf", id.trim(), &[]);
    let o = package(&dir, &kits, &dir.join("app"), &["--target", "aarch64-linux-android"]);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && stderr.contains("--emit shared"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Mach-O build version of the relocatable object `bytes`: its
/// platform (`PLATFORM_IOS` 2, `PLATFORM_IOSSIMULATOR` 7) and minimum OS
/// version (`xxxx.yy.zz` nibbles).
fn macho_build_version(bytes: &[u8]) -> Option<(u32, u32)> {
    let u32le = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let mut at = 32;
    for _ in 0..u32le(16)? {
        let (cmd, size) = (u32le(at)?, u32le(at + 4)? as usize);
        // LC_BUILD_VERSION.
        if cmd == 0x32 {
            return Some((u32le(at + 8)?, u32le(at + 12)?));
        }
        at += size;
    }
    None
}

/// iOS: an object marked for the device or the simulator and the oldest
/// iOS it runs on, from any host and with no kit, which Xcode links. What
/// cannot work there is refused with what to do instead.
#[test]
fn ios_objects_are_marked_for_their_platform_and_the_rest_is_refused() {
    let dir = temp_dir("ios");
    let none = dir.join("no-kits");
    for (triple, platform) in [("aarch64-apple-ios", 2), ("aarch64-apple-ios-sim", 7)] {
        let out = dir.join(format!("{triple}.o"));
        let o = package(&dir, &none, &out, &["--target", triple, "--emit", "obj"]);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "{triple}: {stderr}");
        assert!(stderr.contains("Xcode"), "{stderr}");
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(object_format(&bytes), Some(Format::MachO(0x0100_000c)), "{triple}");
        // iOS 14.0.
        assert_eq!(macho_build_version(&bytes), Some((platform, 14 << 16)), "{triple}");
    }
    for (args, says) in [
        (&["--target", "aarch64-apple-ios"][..], "--emit lib"),
        (&["--target", "aarch64-apple-ios-sim", "--emit", "shared"][..], "--emit lib"),
        (&["--target", "aarch64-apple-ios", "--no-aot"][..], "executable memory"),
        (&["--target", "aarch64-apple-ios", "--emit", "lib", "--runtime", "rust"][..], "--runtime rust"),
    ] {
        let o = package(&dir, &none, &dir.join("app"), args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && stderr.contains(says), "{args:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
