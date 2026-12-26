//! Núcleo de DiskRust: un clon de DiskPart de Windows para Linux (WSL2).
//!
//! El crate está dividido en capas para que cada una evolucione sin arrastrar
//! a las demás:
//!
//! - [`model`]: tipos de dominio (discos, particiones, tablas) sin E/S.
//! - [`partition`]: lectura y validación de tablas GPT y MBR.
//! - [`backend`]: origen de los discos (imágenes de archivo o `/sys/block`).
//! - [`command`]: gramática del REPL, independiente de la ejecución.
//! - [`shell`]: estado de la sesión y ejecución de comandos.
//! - [`format`]: utilidades de presentación (tamaños y tablas de texto).

pub mod backend;
pub mod cli;
pub mod command;
pub mod error;
pub mod format;
pub mod model;
pub mod partition;
pub mod shell;
