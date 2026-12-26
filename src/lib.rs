//! Núcleo de DiskRust: un clon de DiskPart de Windows para Linux (WSL2).
//!
//! El crate está dividido en capas para que cada una evolucione sin arrastrar
//! a las demás:
//!
//! - [`model`]: tipos de dominio (discos, particiones, tablas) sin E/S.
//! - [`partition`]: lectura, validación y escritura de tablas GPT y MBR.
//! - [`fs`]: creación de sistemas de archivos (FAT32) dentro de particiones.
//! - [`ops`]: operaciones de disco (limpiar, convertir, crear, borrar,
//!   formatear, activar y cambiar tipos).
//! - [`backend`]: origen de los discos (imágenes de archivo o `/sys/block`).
//! - [`command`]: gramática del REPL, independiente de la ejecución.
//! - [`size`]: interpretación de tamaños escritos por el usuario.
//! - [`shell`]: estado de la sesión y ejecución de comandos.
//! - [`format`]: utilidades de presentación (tamaños y tablas de texto).

pub mod backend;
pub mod cli;
pub mod command;
pub mod error;
pub mod format;
pub mod fs;
pub mod model;
pub mod ops;
pub mod partition;
pub mod shell;
pub mod size;
