//! Runs inside the AI sandbox: guards, user switch, Landlock, seccomp, then the shell.
fn main() {
    std::process::exit(blobterm_sandbox::init::main(std::env::args_os().collect()));
}
