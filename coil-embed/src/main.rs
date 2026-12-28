//! Packaged-app runner: no interpreter, parser or linker. `coil package
//! --no-aot` appends the program, compiled with the runtime written in Coil,
//! and this maps its code and runs it.

use std::process::exit;

/// `coil package` refuses a runner without this marker (see
/// `coil_cli::is_coil_embed_runner`).
static RUNNER_MARKER: &[u8] = b"coil-embed-runner:v2";

fn main() {
    // Keep the marker in the image through LTO and section GC.
    std::hint::black_box(RUNNER_MARKER);
    run_image();
    eprintln!("coil-embed: not a packaged executable (use `coil package` to build one)");
    exit(1);
}

/// Run the compiled program appended to this executable and exit with its
/// status; returns when there is none.
fn run_image() {
    let fail = |why: String| -> ! {
        eprintln!("error: {why}");
        exit(1)
    };
    let mut package = match coil_cli::embedded_image(coil_native::is_coil_image) {
        Ok(Some(package)) => package,
        Ok(None) => return,
        Err(why) => fail(why),
    };
    let program = match coil_native::load_coil(&package.code, &mut |library, symbol| package.libraries.symbol(library, symbol)) {
        Ok(program) => program,
        Err(why) => fail(format!("the packaged program does not load ({why})")),
    };
    drop(package);
    if !program.unopened.is_empty() {
        fail(program.unopened.join("; "));
    }
    if !program.unbound.is_empty() {
        fail(format!("the program calls C functions this system does not have: {}", program.unbound.join(", ")));
    }
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    // SAFETY: the one run of this module in the process.
    let status = unsafe { program.run_main(&args) };
    // A thread the program left may still run its code until the exit.
    program.leak();
    match status {
        Ok(code) => coil_native::exit_process(code),
        Err(why) => fail(why),
    }
}
