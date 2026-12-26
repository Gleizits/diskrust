//! Orígenes de discos intercambiables.
//!
//! [`Backend`] es el contrato que consume el REPL. En la v1 (solo lectura)
//! basta con enumerar discos; las operaciones de escritura (crear/borrar
//! particiones, formatear, etc.) se añadirán como métodos nuevos de este
//! trait para que cada backend las implemente según su naturaleza.

pub mod image;
pub mod linux;

use crate::error::Result;
use crate::model::DiskInfo;

/// Fuente de discos que puede inspeccionar el shell.
pub trait Backend {
    /// Devuelve todos los discos disponibles, con su tabla de particiones ya
    /// leída (o el motivo por el que no se pudo leer).
    fn list_disks(&self) -> Result<Vec<DiskInfo>>;
}
