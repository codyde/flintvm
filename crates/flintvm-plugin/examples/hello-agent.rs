//! The fake publisher's program for the hello-agent fixture plugin; see
//! `flintvm_plugin::fixtures::hello_agent`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(flintvm_plugin::fixtures::hello_agent::run(&args));
}
