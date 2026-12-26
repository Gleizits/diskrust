//! Orígenes de discos intercambiables.
//!
//! [`Backend`] es el contrato que consume el shell: enumerar discos y
//! ejecutar operaciones de escritura. Cada implementación decide cómo abrir
//! su origen (un archivo de imagen o un dispositivo de bloque) y delega la
//! lógica de particionado en [`crate::ops`].

pub mod image;
pub mod linux;

use crate::error::{Error, Result};
use crate::model::{DiskInfo, FileSystem, Partition, PartitionKind, Scheme};

/// Fuente de discos que puede inspeccionar y modificar el shell.
pub trait Backend {
    /// Devuelve todos los discos disponibles, con su tabla de particiones ya
    /// leída (o el motivo por el que no se pudo leer).
    fn list_disks(&self) -> Result<Vec<DiskInfo>>;

    /// Limpia la tabla de particiones del disco indicado.
    fn clean_disk(&self, disk: &DiskInfo, all: bool) -> Result<()>;

    /// Convierte un disco vacío a GPT o MBR.
    fn convert_disk(&self, disk: &DiskInfo, scheme: Scheme) -> Result<()>;

    /// Crea una partición primaria, extendida o lógica y devuelve su
    /// descripción.
    fn create_partition(
        &self,
        disk: &DiskInfo,
        kind: PartitionKind,
        size_bytes: Option<u64>,
    ) -> Result<Partition>;

    /// Borra una partición del disco indicado.
    fn delete_partition(
        &self,
        disk: &DiskInfo,
        number: u32,
        override_protection: bool,
    ) -> Result<()>;

    /// Formatea una partición con el sistema de archivos indicado.
    fn format_partition(
        &self,
        disk: &DiskInfo,
        number: u32,
        filesystem: FileSystem,
        label: Option<&str>,
        quick: bool,
    ) -> Result<()>;

    /// Marca o desmarca una partición primaria MBR como activa.
    fn set_active(&self, disk: &DiskInfo, number: u32, active: bool) -> Result<()>;

    /// Cambia el identificador de tipo de una partición.
    fn set_partition_id(
        &self,
        disk: &DiskInfo,
        number: u32,
        id: &str,
        override_protection: bool,
    ) -> Result<()>;
}

/// Rechaza operaciones de escritura sobre discos que el sistema marca como
/// solo lectura antes de intentar abrirlos.
pub(crate) fn ensure_writable(disk: &DiskInfo) -> Result<()> {
    if disk.read_only {
        Err(Error::Message(format!(
            "Disk {} is read-only and cannot be modified.",
            disk.id
        )))
    } else {
        Ok(())
    }
}
