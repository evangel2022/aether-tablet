use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;

use aether_archcheck::analyze_file;

fn main() -> ExitCode {
    let mut allow_exit_code = HashSet::new();
    let mut allow_fs = HashSet::new();
    let mut files = Vec::new();
    let mut arguments = std::env::args().skip(1);

    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--allow-exit-code" => {
                let Some(path) = arguments.next() else {
                    eprintln!("aether-archcheck: --allow-exit-code requires a path");
                    return ExitCode::from(2);
                };
                allow_exit_code.insert(PathBuf::from(path));
            }
            "--allow-fs" => {
                let Some(path) = arguments.next() else {
                    eprintln!("aether-archcheck: --allow-fs requires a path");
                    return ExitCode::from(2);
                };
                allow_fs.insert(PathBuf::from(path));
            }
            _ => files.push(PathBuf::from(argument)),
        }
    }

    if files.is_empty() {
        eprintln!("aether-archcheck: no Rust files supplied");
        return ExitCode::from(2);
    }

    let mut failed = false;
    for file in files {
        match analyze_file(
            &file,
            allow_exit_code.contains(&file),
            allow_fs.contains(&file),
        ) {
            Ok(violations) => {
                for violation in violations {
                    eprintln!("{}: {}", file.display(), violation.message);
                    failed = true;
                }
            }
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
