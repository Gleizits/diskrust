//! Taxonomía central de errores.
//!
//! Se implementa `Display` y `Error` a mano (sin `thiserror`) porque la lista
//! de variantes es pequeña y así se mantiene una sola dependencia menos. Los
//! mensajes visibles al usuario están en inglés, igual que la interfaz de
//! DiskPart; los comentarios del código están en español.

use std::fmt;
use std::io;

/// Alias de resultado usado en todo el crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Errores recuperables de DiskRust.
#[derive(Debug)]
pub enum Error {
    /// Error de entrada/salida no clasificado.
    Io(io::Error),
    /// Mensaje ya formateado para el usuario (acceso a archivos, backend, etc.).
    Message(String),
    /// Error de sintaxis o de uso de un comando del REPL.
    Usage(String),
    /// La tabla de particiones existe pero está dañada o es inconsistente.
    InvalidPartitionTable(String),
    /// Se intentó una operación que exige un disco seleccionado.
    NoDiskSelected,
    /// Se intentó una operación que exige una partición seleccionada.
    NoPartitionSelected,
    /// El número de disco indicado no existe en el backend actual.
    DiskNotFound(u32),
    /// El número de partición indicado no existe en el disco seleccionado.
    PartitionNotFound(u32),
    /// Error producido al ejecutar un script, con el número de línea (base 1).
    Script { line: usize, error: Box<Error> },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Message(msg) => write!(f, "{msg}"),
            Error::Usage(msg) => write!(f, "{msg}"),
            Error::InvalidPartitionTable(msg) => write!(f, "Invalid partition table: {msg}"),
            Error::NoDiskSelected => write!(
                f,
                "There is no disk selected. Please select a disk and try again."
            ),
            Error::NoPartitionSelected => write!(
                f,
                "There is no partition selected. Please select a partition and try again."
            ),
            Error::DiskNotFound(id) => {
                write!(
                    f,
                    "Disk {id} does not exist. Use 'list disk' to see valid disks."
                )
            }
            Error::PartitionNotFound(number) => {
                write!(f, "Partition {number} does not exist on the selected disk.")
            }
            Error::Script { line, error } => {
                write!(f, "script error on line {line}: {error}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Script { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Error::Io(value)
    }
}
