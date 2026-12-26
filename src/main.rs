//! Punto de entrada de DiskRust.
//!
//! Selecciona el backend según los argumentos externos (`--image` usa el
//! backend de imágenes; sin él, el backend de discos Linux) y lanza el shell
//! en modo interactivo o de script.

use std::fs::File;
use std::io::{self, BufReader};
use std::process::ExitCode;

use clap::Parser;
use diskrust::backend::Backend;
use diskrust::backend::image::ImageBackend;
use diskrust::backend::linux::{self, LinuxBackend};
use diskrust::cli::Cli;
use diskrust::error::{Error, Result};
use diskrust::shell::Shell;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Los errores de arranque o de script van a stderr para que un
            // script que falla no los confunda con la salida normal.
            eprintln!("diskrust: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    let backend: Box<dyn Backend> = if cli.images.is_empty() {
        if !linux::is_root() {
            eprintln!(
                "warning: not running as root; system disks may be unreadable or unwritable. Use --image to inspect and modify disk images without privileges."
            );
        }
        Box::new(LinuxBackend::new()?)
    } else {
        Box::new(ImageBackend::new(cli.images)?)
    };

    let stdout = io::stdout();
    let mut shell = Shell::new(backend, stdout.lock());
    shell.print_banner()?;

    if let Some(path) = cli.script {
        let file = File::open(&path).map_err(|error| {
            Error::Message(format!("cannot open script '{}': {error}", path.display()))
        })?;
        shell.run_script(BufReader::new(file))
    } else {
        let stdin = io::stdin();
        shell.run_interactive(stdin.lock())
    }
}
