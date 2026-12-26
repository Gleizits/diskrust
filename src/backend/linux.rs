//! Backend para discos reales de Linux (incluido WSL2) usando `/sys/block`.
//!
//! La enumeración lee sysfs:
//! - El tamaño se toma de `/sys/block/<nombre>/size`, que el kernel expresa
//!   siempre en sectores de 512 bytes.
//! - El tamaño de sector lógico se lee de `queue/logical_block_size`.
//! - Metadatos como modelo, extraíble y solo lectura salen de sysfs.
//! - Las particiones se leen abriendo `/dev/<nombre>`; si no hay permisos, el
//!   disco se lista igual y la tabla queda "Unavailable".
//! - Las operaciones de escritura abren `/dev/<nombre>` en lectura/escritura,
//!   sincronizan los datos y piden al kernel releer la tabla (`BLKRRPART`).

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crate::backend::{Backend, ensure_writable};
use crate::error::{Error, Result};
use crate::model::{BusKind, DiskInfo, FileSystem, Partition, PartitionKind, Scheme, TableState};
use crate::ops;
use crate::partition::read_partition_table;

// `BLKRRPART` es _IO(0x12, 0x5F): sin argumentos, pide releer la tabla.
nix::ioctl_none!(blkrrpart, 0x12, 95);

/// Backend que enumera los discos de bloque del sistema.
#[derive(Debug)]
pub struct LinuxBackend {
    sys_block: PathBuf,
}

impl LinuxBackend {
    /// Comprueba que exista `/sys/block`; falla en sistemas que no sean Linux.
    pub fn new() -> Result<Self> {
        Self::with_sys_block(PathBuf::from("/sys/block"))
    }

    /// Constructor con ruta configurable (útil para pruebas).
    pub fn with_sys_block(sys_block: PathBuf) -> Result<Self> {
        if !sys_block.is_dir() {
            return Err(Error::Message(format!(
                "sysfs block directory '{}' is not available; the Linux backend requires /sys/block (use --image on other systems)",
                sys_block.display()
            )));
        }
        Ok(Self { sys_block })
    }

    /// Inspecciona un dispositivo de bloque concreto.
    fn inspect(&self, id: u32, name: &str) -> Result<DiskInfo> {
        let base = self.sys_block.join(name);

        // `size` siempre está en sectores de 512 bytes, sin importar el
        // tamaño de sector lógico del dispositivo.
        let size_sectors = read_trimmed(&base.join("size"))
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let size_bytes = size_sectors.saturating_mul(512);

        let sector_size = read_trimmed(&base.join("queue/logical_block_size"))
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| *value >= 512 && value.is_power_of_two())
            .unwrap_or(512);

        let model = read_trimmed(&base.join("device/model"))
            .ok()
            .filter(|value| !value.is_empty());

        let removable = read_flag(&base.join("removable"));
        let read_only = read_flag(&base.join("ro"));
        let path = format!("/dev/{name}");

        // Sin permisos de lectura sobre el dispositivo, el disco se sigue
        // mostrando en `list disk`, pero la tabla queda como no disponible.
        let table = match fs::File::open(&path) {
            Ok(mut file) => match read_partition_table(&mut file, size_bytes, sector_size) {
                Ok(state) => state,
                Err(Error::InvalidPartitionTable(message)) => {
                    TableState::Unavailable(format!("invalid partition table: {message}"))
                }
                Err(error) => TableState::Unavailable(error.to_string()),
            },
            Err(error) => TableState::Unavailable(format!("cannot open {path}: {error}")),
        };

        Ok(DiskInfo {
            id,
            name: name.to_string(),
            path,
            model,
            size_bytes,
            sector_size,
            bus: bus_from_name(name),
            read_only,
            removable,
            table,
        })
    }

    /// Abre el dispositivo en lectura/escritura, ejecuta la operación y pide
    /// al kernel que relea la tabla. El ioctl es best-effort: si el disco está
    /// en uso puede fallar, pero los bytes ya quedaron escritos y sincronizados.
    fn with_writable<T>(
        &self,
        disk: &DiskInfo,
        operation: impl FnOnce(&mut File) -> Result<T>,
    ) -> Result<T> {
        ensure_writable(disk)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk.path)
            .map_err(|error| {
                Error::Message(format!("cannot open {} for writing: {error}", disk.path))
            })?;
        let result = operation(&mut file)?;
        file.sync_all()?;
        // SAFETY: el descriptor pertenece a un archivo abierto y BLKRRPART no
        // usa puntero de datos; solo se ignora el resultado si el kernel lo niega.
        let _ = unsafe { blkrrpart(file.as_raw_fd()) };
        Ok(result)
    }
}

impl Backend for LinuxBackend {
    fn list_disks(&self) -> Result<Vec<DiskInfo>> {
        let mut names: Vec<String> = fs::read_dir(&self.sys_block)?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| is_whole_disk_name(name))
            .collect();
        // Orden estable para que los números de disco no cambien entre llamadas.
        names.sort();

        let mut disks = Vec::with_capacity(names.len());
        for name in names {
            disks.push(self.inspect(disks.len() as u32, &name)?);
        }
        Ok(disks)
    }

    fn clean_disk(&self, disk: &DiskInfo, all: bool) -> Result<()> {
        self.with_writable(disk, |file| ops::clean(file, disk.size_bytes, all))
    }

    fn convert_disk(&self, disk: &DiskInfo, scheme: Scheme) -> Result<()> {
        self.with_writable(disk, |file| {
            ops::convert(file, disk.size_bytes, disk.sector_size, scheme)
        })
    }

    fn create_partition(
        &self,
        disk: &DiskInfo,
        kind: PartitionKind,
        size_bytes: Option<u64>,
    ) -> Result<Partition> {
        self.with_writable(disk, |file| {
            ops::create_partition(file, disk.size_bytes, disk.sector_size, kind, size_bytes)
        })
    }

    fn delete_partition(
        &self,
        disk: &DiskInfo,
        number: u32,
        override_protection: bool,
    ) -> Result<()> {
        self.with_writable(disk, |file| {
            ops::delete_partition(
                file,
                disk.size_bytes,
                disk.sector_size,
                number,
                override_protection,
            )
        })
    }

    fn format_partition(
        &self,
        disk: &DiskInfo,
        number: u32,
        filesystem: FileSystem,
        label: Option<&str>,
        quick: bool,
    ) -> Result<()> {
        self.with_writable(disk, |file| {
            ops::format_partition(
                file,
                disk.size_bytes,
                disk.sector_size,
                number,
                filesystem,
                label,
                quick,
            )
        })
    }

    fn set_active(&self, disk: &DiskInfo, number: u32, active: bool) -> Result<()> {
        self.with_writable(disk, |file| {
            ops::set_active(file, disk.size_bytes, disk.sector_size, number, active)
        })
    }

    fn set_partition_id(
        &self,
        disk: &DiskInfo,
        number: u32,
        id: &str,
        override_protection: bool,
    ) -> Result<()> {
        self.with_writable(disk, |file| {
            ops::set_partition_id(
                file,
                disk.size_bytes,
                disk.sector_size,
                number,
                id,
                override_protection,
            )
        })
    }
}

/// Devuelve `true` si el usuario efectivo es root (necesario para leer y
/// escribir dispositivos de bloque reales).
pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// Filtra las entradas de `/sys/block` que representan discos completos y no
/// dispositivos virtuales de memoria, loop, ópticos o mapeadores de volumen.
fn is_whole_disk_name(name: &str) -> bool {
    const PREFIXES: [&str; 8] = ["sd", "hd", "vd", "xvd", "nvme", "mmcblk", "md", "dasd"];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Deduce el tipo de bus a partir del nombre del dispositivo.
fn bus_from_name(name: &str) -> BusKind {
    if name.starts_with("nvme") {
        BusKind::Nvme
    } else if name.starts_with("vd") {
        BusKind::VirtIo
    } else if name.starts_with("xvd") {
        BusKind::Xen
    } else if name.starts_with("mmcblk") {
        BusKind::Mmc
    } else if name.starts_with("md") {
        BusKind::Raid
    } else if name.starts_with("sd") || name.starts_with("hd") || name.starts_with("dasd") {
        BusKind::Scsi
    } else {
        BusKind::Unknown
    }
}

fn read_trimmed(path: &Path) -> std::io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

fn read_flag(path: &Path) -> bool {
    read_trimmed(path)
        .map(|value| value == "1")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtra_dispositivos_virtuales() {
        assert!(is_whole_disk_name("sda"));
        assert!(is_whole_disk_name("nvme0n1"));
        assert!(is_whole_disk_name("mmcblk0"));
        assert!(is_whole_disk_name("vda"));
        assert!(!is_whole_disk_name("loop0"));
        assert!(!is_whole_disk_name("ram15"));
        assert!(!is_whole_disk_name("zram0"));
        assert!(!is_whole_disk_name("dm-0"));
        assert!(!is_whole_disk_name("sr0"));
    }

    #[test]
    fn deduce_bus_por_nombre() {
        assert_eq!(bus_from_name("nvme0n1"), BusKind::Nvme);
        assert_eq!(bus_from_name("vda"), BusKind::VirtIo);
        assert_eq!(bus_from_name("sda"), BusKind::Scsi);
        assert_eq!(bus_from_name("mmcblk0"), BusKind::Mmc);
        assert_eq!(bus_from_name("md0"), BusKind::Raid);
        assert_eq!(bus_from_name("otro"), BusKind::Unknown);
    }

    #[test]
    fn falla_si_sys_block_no_existe() {
        assert!(LinuxBackend::with_sys_block(PathBuf::from("/ruta/inexistente")).is_err());
    }

    #[test]
    fn lista_discos_del_sysfs_simulado() {
        // Se crea un sysfs mínimo en un directorio temporal.
        let root = std::env::temp_dir().join(format!("diskrust-sysfs-{}", std::process::id()));
        let base = root.join("sda");
        fs::create_dir_all(base.join("queue")).unwrap();
        fs::write(base.join("size"), "2048\n").unwrap();
        fs::write(base.join("queue/logical_block_size"), "512\n").unwrap();
        fs::write(base.join("removable"), "0\n").unwrap();
        fs::write(base.join("ro"), "1\n").unwrap();

        let backend = LinuxBackend::with_sys_block(root.clone()).unwrap();
        let disks = backend.list_disks().unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].name, "sda");
        assert_eq!(disks[0].size_bytes, 2048 * 512);
        assert!(disks[0].read_only);
        assert!(!disks[0].removable);
        // No existe /dev/sda en la prueba: la tabla debe quedar Unavailable.
        assert!(matches!(disks[0].table, TableState::Unavailable(_)));

        let _ = fs::remove_dir_all(&root);
    }
}
