use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let Some(arg) = args.next().filter(|_| args.next().is_none()) else {
        return usage_error();
    };
    if arg == "--help" || arg == "-h" {
        println!(
            "enumeray [-h | --help | --version]\n\nDevelopment build. Sharing and submission are planned."
        );
    } else if arg == "--version" {
        println!(
            "enumeray {} (API major 2, development only)",
            env!("CARGO_PKG_VERSION")
        );
    } else {
        return usage_error();
    }
    ExitCode::SUCCESS
}

fn usage_error() -> ExitCode {
    eprintln!("enumeray requires --help or --version in this development build.");
    ExitCode::from(2)
}
