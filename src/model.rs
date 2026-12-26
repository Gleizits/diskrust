//! Modelo de dominio: describe discos, particiones y tablas sin depender de
//! cómo se obtuvieron (archivo de imagen, dispositivo de bloque, etc.).

use std::fmt;

/// Esquema de particionado detectado en un disco.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// GUID Partition Table (UEFI).
    Gpt,
    /// Master Boot Record clásico (BIOS), con o sin particiones lógicas.
    Mbr,
}

impl Scheme {
    /// Etiqueta corta para mostrar en pantalla.
    pub fn label(self) -> &'static str {
        match self {
            Scheme::Gpt => "GPT",
            Scheme::Mbr => "MBR",
        }
    }
}

/// Tipo de bus o soporte físico del disco; se usa solo para presentación.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusKind {
    Nvme,
    Scsi,
    VirtIo,
    Xen,
    Mmc,
    Raid,
    File,
    Unknown,
}

impl fmt::Display for BusKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            BusKind::Nvme => "NVMe",
            BusKind::Scsi => "SCSI",
            BusKind::VirtIo => "VirtIO",
            BusKind::Xen => "Xen",
            BusKind::Mmc => "MMC",
            BusKind::Raid => "RAID",
            BusKind::File => "File",
            BusKind::Unknown => "Unknown",
        };
        f.write_str(label)
    }
}

/// Estado de la tabla de particiones de un disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableState {
    /// La tabla se leyó y validó correctamente.
    Present(PartitionTable),
    /// El disco no tiene una tabla reconocible (por ejemplo, está vacío).
    Absent,
    /// No se pudo leer o la tabla está dañada; el texto explica el motivo.
    Unavailable(String),
}

/// Tabla de particiones ya interpretada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionTable {
    pub scheme: Scheme,
    /// Identificador del disco: GUID para GPT, firma de disco para MBR.
    pub disk_id: Option<String>,
    /// Espacio libre dentro del área utilizable de la tabla.
    pub free_bytes: u64,
    pub partitions: Vec<Partition>,
    /// Advertencias de lectura (por ejemplo, uso de la copia de respaldo GPT).
    pub notes: Vec<String>,
}

/// Una partición individual, ya sea primaria, extendida (contenedor) o lógica.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// Número visible: 1..4 para primarias MBR, 5+ para lógicas, índice+1 en GPT.
    pub number: u32,
    /// Nombre descriptivo del tipo (en MBR: Primary/Extended/Logical).
    pub type_name: String,
    /// GUID de tipo (GPT) o código hexadecimal del tipo (MBR, ej. `0x07`).
    pub type_id: String,
    pub size_bytes: u64,
    pub offset_bytes: u64,
    pub bootable: bool,
    pub name: Option<String>,
    /// GUID único de la partición (GPT) o `None` en MBR.
    pub unique_id: Option<String>,
    /// Atributos GPT de 64 bits, si aplica.
    pub attributes: Option<u64>,
    /// Verdadero si es una partición lógica dentro de una extendida.
    pub logical: bool,
    /// Verdadero si es el contenedor extendido (no representa datos propios).
    pub container: bool,
}

/// Clase de partición que se desea crear en un disco.
///
/// Las particiones extendidas y lógicas solo existen en el esquema MBR; GPT
/// usa únicamente particiones primarias (sin contenedor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionKind {
    /// Partición primaria (GPT o MBR).
    Primary,
    /// Contenedor extendido MBR que aloja particiones lógicas.
    Extended,
    /// Partición lógica MBR dentro de un contenedor extendido.
    Logical,
}

impl PartitionKind {
    /// Nombre corto usado en ayuda y mensajes.
    pub fn label(self) -> &'static str {
        match self {
            PartitionKind::Primary => "Primary",
            PartitionKind::Extended => "Extended",
            PartitionKind::Logical => "Logical",
        }
    }
}

/// Sistema de archivos que DiskRust puede crear sobre una partición.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSystem {
    /// FAT32 con tablas FAT y directorio raíz propios.
    Fat32,
}

impl FileSystem {
    /// Etiqueta corta que se muestra en la interfaz.
    pub fn label(self) -> &'static str {
        match self {
            FileSystem::Fat32 => "FAT32",
        }
    }
}

/// Información completa de un disco tal como la entrega un backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskInfo {
    /// Número de disco mostrado por el REPL (0..N).
    pub id: u32,
    /// Nombre corto del dispositivo o archivo (ej. `sda`, `imagen.img`).
    pub name: String,
    /// Ruta accesible (`/dev/sda` o la ruta del archivo de imagen).
    pub path: String,
    pub model: Option<String>,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub bus: BusKind,
    pub read_only: bool,
    pub removable: bool,
    pub table: TableState,
}
