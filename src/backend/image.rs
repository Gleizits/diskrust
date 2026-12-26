//! Backend sobre archivos de imagen de disco.
//!
//! Es el modo seguro para WSL2 y para las pruebas: nunca toca dispositivos
//! reales, solo lee los archivos indicados con `--image`. Cada imagen se
//! presenta como un disco independiente numerado desde 0.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use crate::backend::Backend;
use crate::error::{Error, Result};
use crate::model::{BusKind, DiskInfo, TableState};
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
}

impl Backend for ImageBackend {
    fn list_disks(&self) -> Result<Vec<DiskInfo>> {
        self.images
            .iter()
            .enumerate()
            .map(|(index, path)| self.inspect(index as u32, path))
            .collect()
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
}
