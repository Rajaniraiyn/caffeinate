mod cli;
mod runtime;
mod terminal;

fn main() {
    use std::io::{self, Write};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let status = match cli::parse(&args) {
        Ok((options, command)) => runtime::run(&options, command),
        Err(cli::Exit::Output(text)) => {
            let _ = io::stdout().write_all(text.as_bytes());
            0
        }
        Err(cli::Exit::Usage(text)) => {
            let _ = io::stderr().write_all(text.as_bytes());
            2
        }
    };
    std::process::exit(status);
}
