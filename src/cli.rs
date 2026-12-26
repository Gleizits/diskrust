//! Argumentos externos de la línea de comandos (no del REPL).
//!
//! Se usa `clap` solo para esto: el modo interactivo y los scripts de DiskPart
//! tienen su propia gramática en [`crate::command`].

use std::path::PathBuf;

use clap::Parser;

/// Argumentos de proceso de DiskRust.
#[derive(Debug, Parser)]
#[command(
    name = "diskrust",
    version,
    about = "A DiskPart-compatible disk manager for Linux and disk images"
)]
pub struct Cli {
    // Imagen de disco a inspeccionar; puede repetirse para exponer varias imágenes.
    #[arg(
        short = 'i',
        long = "image",
        value_name = "FILE",
        help = "Disk image file to inspect or modify (repeatable)"
    )]
    pub images: Vec<PathBuf>,

    // Ruta del script con comandos a ejecutar; si falta, se abre el REPL.
    #[arg(
        short = 's',
        long = "script",
        value_name = "FILE",
        help = "Run commands from FILE and exit (like diskpart /s)"
    )]
    pub script: Option<PathBuf>,
}
