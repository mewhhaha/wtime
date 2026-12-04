#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Command-line interface for `wtime-bindgen`, generating idiomatic Rust host traits and
//! `TypedComponentFunc` wrappers from `.wit` files.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use wtime_bindgen::{BindgenOptions, generate_bindings};

const USAGE: &str = "\
Usage: wtime-bindgen <input.wit> [OPTIONS]

Options:
  -o, --output <output.rs>       Write generated Rust code to <output.rs> (default: stdout)
  --world <name>                 Target a specific WIT world
  --async-exports                Emit async wrapper methods for all exported functions
  --async-imports                Emit AsyncHost traits and add_to_linker_async for all imports
  --derive-serde                 Derive serde::Serialize and serde::Deserialize on eligible types
  --module-prefix <path>         Override runtime crate path (default: wtime_component_host)
  -h, --help                     Print this help message
  -V, --version                  Print version information";

struct CliArgs {
    input: PathBuf,
    output: Option<PathBuf>,
    opts: BindgenOptions,
}

enum ParseOutcome {
    Run(CliArgs),
    Help,
    Version,
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
    let mut iter = args.into_iter();
    let _program = iter.next();

    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut opts = BindgenOptions::default();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            "-o" | "--output" => {
                let path = iter
                    .next()
                    .ok_or_else(|| format!("missing path argument after '{arg}'"))?;
                output = Some(PathBuf::from(path));
            }
            "--world" => {
                let world = iter
                    .next()
                    .ok_or_else(|| "missing world name after '--world'".to_owned())?;
                opts.world = Some(world);
            }
            "--async-exports" => opts.async_exports = true,
            "--async-imports" => opts.async_imports = true,
            "--derive-serde" => opts.derive_serde = true,
            "--module-prefix" => {
                let prefix = iter
                    .next()
                    .ok_or_else(|| "missing path after '--module-prefix'".to_owned())?;
                opts.module_prefix = prefix;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{other}'"));
            }
            path => {
                if input.is_some() {
                    return Err(format!("unexpected extra positional argument '{path}'"));
                }
                input = Some(PathBuf::from(path));
            }
        }
    }

    let Some(input) = input else {
        return Err("missing required <input.wit> file path".to_owned());
    };

    Ok(ParseOutcome::Run(CliArgs {
        input,
        output,
        opts,
    }))
}

fn main() -> ExitCode {
    match parse_args(env::args()) {
        Ok(ParseOutcome::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Version) => {
            println!("wtime-bindgen {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Run(cli)) => {
            let wit_source = match fs::read_to_string(&cli.input) {
                Ok(src) => src,
                Err(err) => {
                    eprintln!("error: failed to read '{}': {err}", cli.input.display());
                    return ExitCode::from(1);
                }
            };
            let generated = match generate_bindings(&wit_source, &cli.opts) {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(1);
                }
            };
            if let Some(out_path) = cli.output {
                if let Err(err) = fs::write(&out_path, generated) {
                    eprintln!("error: failed to write '{}': {err}", out_path.display());
                    return ExitCode::from(1);
                }
            } else {
                print!("{generated}");
            }
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("error: {msg}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
