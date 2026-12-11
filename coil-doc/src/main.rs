//! `coil-doc`: documentation generator; `coil doc` re-execs it.

fn main() {
    coil_build_id::check_parent("coil-doc");
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(coil_args::completion::SPEC_FLAG) {
        print!("{}", coil_args::completion::write_spec(&coil_doc::app::command()));
        return;
    }
    std::process::exit(coil_doc::app::run(&args));
}
