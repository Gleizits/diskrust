//! Backend sobre archivos de imagen de disco.
//!
//! Es el modo seguro para WSL2 y para las pruebas: nunca toca dispositivos
//! reales, solo inspecciona o modifica los archivos indicados con `--image`.
//! Cada imagen se presenta como un disco independiente numerado desde 0.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::backend::{Backend, ensure_writable};
use crate::error::{Error, Result};
use crate::model::{BusKind, DiskInfo, FileSystem, Partition, PartitionKind, Scheme, TableState};
use crate::ops;
use crate::partition::read_partition_table;

/// Tamaño de sector lógico asumido para las imágenes (las imágenes MBR/GPT
/// habituales usan 512 bytes).
pub const IMAGE_SECTOR_SIZE: u32 = 512;

/// Backend que expone una lista fija de imágenes de disco.
#[derive(Debug)]
pub struct ImageBackend {
    images: Vec<PathBuf>,
}

impl ImageBackend {
    /// Valida que todas las rutas existan y sean archivos regulares.
    pub fn new<I, P>(paths: I) -> Result<Self>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        let images: Vec<PathBuf> = paths.into_iter().map(Into::into).collect();
        if images.is_empty() {
            return Err(Error::Message("no image files were provided".to_string()));
        }
        for path in &images {
            let metadata = fs::metadata(path).map_err(|error| {
                Error::Message(format!("cannot access image '{}': {error}", path.display()))
            })?;
            if !metadata.is_file() {
                return Err(Error::Message(format!(
                    "image path '{}' is not a regular file",
                    path.display()
                )));
            }
        }
        Ok(Self { images })
    }

    /// Inspecciona una imagen y construye su `DiskInfo`.
    fn inspect(&self, id: u32, path: &Path) -> Result<DiskInfo> {
        let metadata = fs::metadata(path)?;
        let size_bytes = metadata.len();
        let mut file = File::open(path)?;

        // Un error de tabla dañada no debe impedir listar el disco: se
        // refleja como "Unavailable" con el motivo para mostrarlo al usuario.
        let table = match read_partition_table(&mut file, size_bytes, IMAGE_SECTOR_SIZE) {
            Ok(state) => state,
            Err(Error::InvalidPartitionTable(message)) => {
                TableState::Unavailable(format!("invalid partition table: {message}"))
            }
            Err(error) => TableState::Unavailable(error.to_string()),
        };

        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        Ok(DiskInfo {
            id,
            name,
            path: path.display().to_string(),
            model: None,
            size_bytes,
            sector_size: IMAGE_SECTOR_SIZE,
            bus: BusKind::File,
            read_only: false,
            removable: false,
            table,
        })
    }

    fn image_path(&self, disk: &DiskInfo) -> Result<&Path> {
        self.images
            .get(disk.id as usize)
            .map(PathBuf::as_path)
            .ok_or(Error::DiskNotFound(disk.id))
    }

    /// Abre la imagen en lectura/escritura, ejecuta la operación y fuerza la
    /// sincronización con el disco antes de devolver el resultado.
    fn with_writable<T>(
        &self,
        disk: &DiskInfo,
        operation: impl FnOnce(&mut File) -> Result<T>,
    ) -> Result<T> {
        ensure_writable(disk)?;
        let path = self.image_path(disk)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| {
                Error::Message(format!(
                    "cannot open image '{}' for writing: {error}",
                    path.display()
                ))
            })?;
        let result = operation(&mut file)?;
        file.sync_all()?;
        Ok(result)
    }
}

impl Backend for ImageBackend {
    fn list_disks(&self) -> Result<Vec<DiskInfo>> {
        self.images
            .iter()
            .enumerate()
            .map(|(index, path)| self.inspect(index as u32, path))
            .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::model::Scheme;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Archivo temporal mínimo sin dependencias externas (se borra al soltar).
    struct TempImage {
        path: PathBuf,
    }

    impl TempImage {
        fn new(contents: &[u8]) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("diskrust-test-{}-{unique}.img", std::process::id()));
            fs::write(&path, contents).unwrap();
            Self { path }
        }
    }

    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// Construye una imagen MBR diminuta con una sola partición primaria.
    fn mbr_image() -> Vec<u8> {
        let mut image = vec![0u8; 512 * 64];
        image[510] = 0x55;
        image[511] = 0xAA;
        image[446 + 4] = 0x07;
        image[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        image[446 + 12..446 + 16].copy_from_slice(&10u32.to_le_bytes());
        image
    }

    #[test]
    fn lista_imagenes_con_su_tabla() {
        let temp = TempImage::new(&mbr_image());
        let backend = ImageBackend::new([temp.path.clone()]).unwrap();
        let disks = backend.list_disks().unwrap();
        assert_eq!(disks.len(), 1);
        let disk = &disks[0];
        assert_eq!(disk.id, 0);
        assert_eq!(disk.bus, BusKind::File);
        assert_eq!(disk.sector_size, IMAGE_SECTOR_SIZE);
        match &disk.table {
            TableState::Present(table) => {
                assert_eq!(table.scheme, Scheme::Mbr);
                assert_eq!(table.partitions.len(), 1);
            }
            other => panic!("se esperaba tabla presente, llegó {other:?}"),
        }
    }

    #[test]
    fn imagen_vacia_no_tiene_tabla() {
        let temp = TempImage::new(&[0u8; 4096]);
        let backend = ImageBackend::new([temp.path.clone()]).unwrap();
        let disks = backend.list_disks().unwrap();
        assert_eq!(disks[0].table, TableState::Absent);
    }

    #[test]
    fn rechaza_rutas_inexistentes_o_directorios() {
        let missing = std::env::temp_dir().join("diskrust-no-existe-xyz.img");
        assert!(ImageBackend::new([missing]).is_err());
        assert!(ImageBackend::new([std::env::temp_dir()]).is_err());
        assert!(ImageBackend::new(Vec::<PathBuf>::new()).is_err());
    }

    #[test]
    fn escribe_y_persiste_cambios_en_una_imagen() {
        let temp = TempImage::new(&vec![0u8; 16 * 1024 * 1024]);
        let backend = ImageBackend::new([temp.path.clone()]).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        assert_eq!(disk.table, TableState::Absent);

        backend.convert_disk(&disk, Scheme::Gpt).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        assert!(matches!(
            &disk.table,
            TableState::Present(table) if table.scheme == Scheme::Gpt
        ));

        let created = backend
            .create_partition(&disk, PartitionKind::Primary, Some(1024 * 1024))
            .unwrap();
        assert_eq!(created.number, 1);
        let disk = backend.list_disks().unwrap().remove(0);
        match &disk.table {
            TableState::Present(table) => assert_eq!(table.partitions.len(), 1),
            other => panic!("se esperaba tabla presente, llegó {other:?}"),
        }

        backend.delete_partition(&disk, 1, false).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        match &disk.table {
            TableState::Present(table) => assert!(table.partitions.is_empty()),
            other => panic!("se esperaba tabla presente, llegó {other:?}"),
        }

        backend.clean_disk(&disk, false).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        assert_eq!(disk.table, TableState::Absent);
    }

    #[test]
    fn formatea_cambia_tipo_y_activa_persistiendo_en_imagen() {
        let size = 37 * 1024 * 1024;
        let temp = TempImage::new(&vec![0u8; size]);
        let backend = ImageBackend::new([temp.path.clone()]).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        backend.convert_disk(&disk, Scheme::Mbr).unwrap();
        let disk = backend.list_disks().unwrap().remove(0);
        let partition = backend
            .create_partition(&disk, PartitionKind::Primary, Some(36 * 1024 * 1024))
            .unwrap();
        let disk = backend.list_disks().unwrap().remove(0);

        backend
            .format_partition(
                &disk,
                partition.number,
                FileSystem::Fat32,
                Some("Data"),
                true,
            )
            .unwrap();
        backend
            .set_partition_id(&disk, partition.number, "0x0C", false)
            .unwrap();
        backend.set_active(&disk, partition.number, true).unwrap();

        let raw = fs::read(&temp.path).unwrap();
        let start = partition.offset_bytes as usize;
        assert_eq!(&raw[start + 510..start + 512], &[0x55, 0xAA]);
        assert_eq!(&raw[start + 71..start + 82], b"DATA       ");

        let disk = backend.list_disks().unwrap().remove(0);
        let table = match &disk.table {
            TableState::Present(table) => table,
            other => panic!("se esperaba tabla presente, llegó {other:?}"),
        };
        assert_eq!(table.partitions[0].type_id, "0x0C");
        assert!(table.partitions[0].bootable);
    }
}
