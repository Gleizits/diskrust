//! Formateo FAT32 (Microsoft FAT32 File System Specification).
//!
//! La implementacion crea una geometria valida para el tamaño de la particion
//! y el tamaño de sector logicos:
//! - Sector de arranque con BPB FAT32, copia de respaldo en el sector 6 y
//!   sector FSInfo en el 1 (con su respaldo en el 7).
//! - Dos copias identicas de la tabla FAT, con las entradas reservadas y el
//!   cluster raiz marcado como fin de cadena.
//! - Cluster raiz vacio.
//!
//! Un formateo `quick` solo reinicia la zona de metadatos (reservados, FATs y
//! cluster raiz); un formateo completo pone a cero antes toda la particion.
//! No se toca ningun byte fuera de `[partition_offset, partition_offset +
//! partition_size)`.

use std::io::{Read, Seek, Write};

use uuid::Uuid;

use crate::error::{Error, Result};
use crate::partition::{write_at, zero_range};

const RESERVED_SECTORS: u64 = 32;
const NUM_FATS: u64 = 2;
const FSINFO_SECTOR: u64 = 1;
const BACKUP_BOOT_SECTOR: u64 = 6;
const BACKUP_FSINFO_SECTOR: u64 = 7;
const FAT_ENTRY_BYTES: u64 = 4;
/// FAT32 exige al menos 65,525 clusters para no confundirse con FAT16.
const MIN_CLUSTERS: u64 = 65_525;
/// Numeros de cluster validos van de 2 a 0x0FFFFFF6; los valores superiores
/// estan reservados para fin de cadena, cluster defectuoso y marcas especiales.
const MAX_CLUSTERS: u64 = 0x0FFF_FFF5;
/// Se limita el cluster a 32 KiB, el maximo recomendado por Microsoft.
const MAX_CLUSTER_BYTES: u64 = 32 * 1024;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Geometria minima necesaria para escribir una FAT32 coherente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    total_sectors: u64,
    sectors_per_cluster: u64,
    fat_sectors: u64,
    data_start_sector: u64,
    cluster_count: u64,
}

/// Formatea una particion como FAT32.
///
/// `partition_offset` es el byte absoluto donde empieza la particion y
/// `partition_size` su longitud; ambos deben estar alineados al tamaño de
/// sector. `label` se normaliza a mayusculas y se rellena con espacios hasta
/// los 11 bytes del BPB. Si `quick` es falso se sobrescribe con ceros toda la
/// particion antes de escribir los metadatos.
pub fn format<R: Read + Write + Seek>(
    reader: &mut R,
    partition_offset: u64,
    partition_size: u64,
    sector_size: u32,
    label: Option<&str>,
    quick: bool,
) -> Result<()> {
    let label = normalize_label(label)?;
    let layout = plan_layout(partition_size, sector_size)?;
    partition_offset
        .checked_add(partition_size)
        .ok_or_else(|| Error::Message("partition range overflows".to_string()))?;
    let sector = u64::from(sector_size);

    let meta_sectors = RESERVED_SECTORS
        .checked_add(
            NUM_FATS
                .checked_mul(layout.fat_sectors)
                .ok_or_else(|| Error::Message("FAT32 metadata size overflows".to_string()))?,
        )
        .and_then(|value| value.checked_add(layout.sectors_per_cluster))
        .ok_or_else(|| Error::Message("FAT32 metadata size overflows".to_string()))?;
    let meta_bytes = meta_sectors
        .checked_mul(sector)
        .ok_or_else(|| Error::Message("FAT32 metadata size overflows".to_string()))?;
    if meta_bytes > partition_size {
        return Err(Error::Message(
            "partition is too small for FAT32 metadata".to_string(),
        ));
    }

    if quick {
        zero_range(reader, partition_offset, meta_bytes)?;
    } else {
        zero_range(reader, partition_offset, partition_size)?;
    }

    let hidden_sectors = (partition_offset / sector).min(u64::from(u32::MAX)) as u32;
    let boot = build_boot_sector(&layout, sector_size, hidden_sectors, &label);
    let fsinfo = build_fsinfo(&layout, sector_size);

    write_at(reader, partition_offset, &boot)?;
    write_at(reader, partition_offset + FSINFO_SECTOR * sector, &fsinfo)?;
    write_at(
        reader,
        partition_offset + BACKUP_BOOT_SECTOR * sector,
        &boot,
    )?;
    write_at(
        reader,
        partition_offset + BACKUP_FSINFO_SECTOR * sector,
        &fsinfo,
    )?;

    let fat1_offset = partition_offset + RESERVED_SECTORS * sector;
    let fat2_offset = fat1_offset + layout.fat_sectors * sector;
    let first_fat_sector = build_first_fat_sector(sector_size);
    write_at(reader, fat1_offset, &first_fat_sector)?;
    write_at(reader, fat2_offset, &first_fat_sector)?;
    Ok(())
}

/// Calcula la geometria FAT32 para un tamaño de particion y sector.
///
/// Empieza con un cluster objetivo segun el volumen y lo duplica o reduce a
/// la mitad hasta que la cantidad de clusters entre en el rango valido de
/// FAT32. La busqueda del tamaño de FAT es binaria sobre el numero de sectores
/// que declara `BPB_FATSz32`; la monotonia de la funcion garantiza el minimo
/// tamaño que cubre todas las entradas necesarias.
fn plan_layout(partition_size: u64, sector_size: u32) -> Result<Layout> {
    if !matches!(sector_size, 512 | 1024 | 2048 | 4096) {
        return Err(Error::Message(format!(
            "unsupported sector size for FAT32: {sector_size} bytes (expected 512, 1024, 2048 or 4096)"
        )));
    }
    let sector = u64::from(sector_size);
    if partition_size == 0 || !partition_size.is_multiple_of(sector) {
        return Err(Error::Message(
            "partition size is not a multiple of the sector size".to_string(),
        ));
    }
    let total_sectors = partition_size / sector;
    if total_sectors > u64::from(u32::MAX) {
        return Err(Error::Message(
            "partition is too large for FAT32 (the 32-bit sector count overflows)".to_string(),
        ));
    }

    let max_spc = (MAX_CLUSTER_BYTES / sector).max(1);
    let target = target_cluster_bytes(partition_size);
    let mut spc = (target / sector).clamp(1, max_spc);

    loop {
        let layout = layout_for_spc(total_sectors, spc, sector_size);
        if layout.cluster_count > MAX_CLUSTERS {
            if spc >= max_spc {
                return Err(Error::Message(
                    "partition is too large for FAT32 with 32 KiB clusters".to_string(),
                ));
            }
            spc *= 2;
        } else if layout.cluster_count < MIN_CLUSTERS {
            if spc == 1 {
                return Err(Error::Message(
                    "partition is too small for FAT32 (at least 65,525 clusters are required)"
                        .to_string(),
                ));
            }
            spc /= 2;
        } else {
            return Ok(layout);
        }
    }
}

/// Tamano de cluster deseado segun el volumen; valores potencia de dos para
/// que la division entre el tamaño de sector siga siendo potencia de dos.
fn target_cluster_bytes(partition_size: u64) -> u64 {
    if partition_size <= 64 * MIB {
        512
    } else if partition_size <= 128 * MIB {
        1024
    } else if partition_size <= 256 * MIB {
        2048
    } else if partition_size <= 8 * GIB {
        4096
    } else if partition_size <= 16 * GIB {
        8 * 1024
    } else if partition_size <= 32 * GIB {
        16 * 1024
    } else {
        32 * 1024
    }
}

/// Construye la geometria para un `spc` concreto buscando el menor
/// `BPB_FATSz32` que cubra todas las entradas de la FAT.
fn layout_for_spc(total_sectors: u64, spc: u64, sector_size: u32) -> Layout {
    let mut lo = 1u64;
    let mut hi = total_sectors.max(1);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let required = required_fat_sectors(total_sectors, mid, spc, sector_size);
        if required <= mid {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let fat_sectors = lo;
    let data_start_sector = RESERVED_SECTORS + NUM_FATS * fat_sectors;
    let data_sectors = total_sectors.saturating_sub(data_start_sector);
    Layout {
        total_sectors,
        sectors_per_cluster: spc,
        fat_sectors,
        data_start_sector,
        cluster_count: data_sectors / spc,
    }
}

fn required_fat_sectors(total_sectors: u64, fat_sectors: u64, spc: u64, sector_size: u32) -> u64 {
    let overhead = RESERVED_SECTORS + NUM_FATS * fat_sectors;
    if overhead >= total_sectors {
        return 1;
    }
    let clusters = (total_sectors - overhead) / spc;
    let entries = clusters + 2;
    let bytes = entries.saturating_mul(FAT_ENTRY_BYTES);
    bytes.div_ceil(u64::from(sector_size)).max(1)
}

/// Normaliza la etiqueta a 11 bytes en mayusculas rellenos con espacios.
fn normalize_label(label: Option<&str>) -> Result<[u8; 11]> {
    let raw = label.unwrap_or("NO NAME");
    if raw.is_empty() {
        return Err(Error::Usage("Volume label cannot be empty.".to_string()));
    }
    if !raw.is_ascii() {
        return Err(Error::Usage(
            "Volume label must contain only ASCII characters.".to_string(),
        ));
    }
    if raw.len() > 11 {
        return Err(Error::Usage(
            "Volume label must be at most 11 characters.".to_string(),
        ));
    }
    if !raw.bytes().all(|byte| (0x20..=0x7E).contains(&byte)) {
        return Err(Error::Usage(
            "Volume label contains invalid characters.".to_string(),
        ));
    }

    let mut out = [b' '; 11];
    for (index, byte) in raw.bytes().enumerate() {
        out[index] = byte.to_ascii_uppercase();
    }
    Ok(out)
}

fn build_boot_sector(
    layout: &Layout,
    sector_size: u32,
    hidden_sectors: u32,
    label: &[u8; 11],
) -> Vec<u8> {
    let mut sector = vec![0u8; sector_size as usize];
    sector[0] = 0xEB;
    sector[1] = 0x58;
    sector[2] = 0x90;
    sector[3..11].copy_from_slice(b"MSWIN4.1");
    sector[11..13].copy_from_slice(&(sector_size as u16).to_le_bytes());
    sector[13] = layout.sectors_per_cluster as u8;
    sector[14..16].copy_from_slice(&(RESERVED_SECTORS as u16).to_le_bytes());
    sector[16] = NUM_FATS as u8;
    // RootEntCnt (17..19) y TotSec16 (19..21) quedan en cero en FAT32.
    sector[21] = 0xF8;
    // FATSz16 (22..24) queda en cero.
    sector[24..26].copy_from_slice(&63u16.to_le_bytes());
    sector[26..28].copy_from_slice(&255u16.to_le_bytes());
    sector[28..32].copy_from_slice(&hidden_sectors.to_le_bytes());
    sector[32..36].copy_from_slice(&(layout.total_sectors as u32).to_le_bytes());
    sector[36..40].copy_from_slice(&(layout.fat_sectors as u32).to_le_bytes());
    // ExtFlags (40..42) y FSVer (42..44) quedan en cero.
    sector[44..48].copy_from_slice(&2u32.to_le_bytes());
    sector[48..50].copy_from_slice(&(FSINFO_SECTOR as u16).to_le_bytes());
    sector[50..52].copy_from_slice(&(BACKUP_BOOT_SECTOR as u16).to_le_bytes());
    sector[64] = 0x80;
    sector[66] = 0x29;
    sector[67..71].copy_from_slice(&random_volume_id().to_le_bytes());
    sector[71..82].copy_from_slice(label);
    sector[82..90].copy_from_slice(b"FAT32   ");
    sector[510] = 0x55;
    sector[511] = 0xAA;
    sector
}

fn build_fsinfo(layout: &Layout, sector_size: u32) -> Vec<u8> {
    let mut info = vec![0u8; sector_size as usize];
    info[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    let free_count = layout.cluster_count.saturating_sub(1) as u32;
    info[488..492].copy_from_slice(&free_count.to_le_bytes());
    let next_free = if layout.cluster_count > 1 {
        3u32
    } else {
        0xFFFF_FFFF
    };
    info[492..496].copy_from_slice(&next_free.to_le_bytes());
    info[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    info
}

fn build_first_fat_sector(sector_size: u32) -> Vec<u8> {
    let mut sector = vec![0u8; sector_size as usize];
    // Entrada 0: medio 0xF8 en los bits bajos y unos en los altos.
    // Entrada 1: valor reservado/limpio.
    // Entrada 2: fin de cadena para el cluster raiz.
    let entries: [u32; 3] = [0x0FFF_FFF8, 0x0FFF_FFFF, 0x0FFF_FFFF];
    for (index, value) in entries.iter().enumerate() {
        sector[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    sector
}

fn random_volume_id() -> u32 {
    let uuid = Uuid::new_v4();
    let raw: [u8; 4] = uuid.as_bytes()[0..4].try_into().expect("UUID has 16 bytes");
    let value = u32::from_le_bytes(raw);
    if value == 0 { 1 } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SECTOR: u32 = 512;
    const PART_OFFSET: u64 = MIB;
    const PART_BYTES: u64 = 36 * MIB;

    fn read_u16(data: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
    }

    fn read_u32(data: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    fn image() -> Cursor<Vec<u8>> {
        let total = (PART_OFFSET + PART_BYTES + 4096) as usize;
        Cursor::new(vec![0xA5u8; total])
    }

    #[test]
    fn formatea_fat32_quick_con_bpb_fsinfo_y_dos_fats() {
        let mut cursor = image();
        format(
            &mut cursor,
            PART_OFFSET,
            PART_BYTES,
            SECTOR,
            Some("Data1"),
            true,
        )
        .unwrap();

        let bytes = cursor.into_inner();
        let offset = PART_OFFSET as usize;
        let partition = &bytes[offset..offset + PART_BYTES as usize];

        assert!(bytes[..offset].iter().all(|byte| *byte == 0xA5));
        assert!(
            bytes[offset + PART_BYTES as usize..]
                .iter()
                .all(|byte| *byte == 0xA5)
        );

        let boot = &partition[..SECTOR as usize];
        assert_eq!(&boot[0..3], &[0xEB, 0x58, 0x90]);
        assert_eq!(&boot[3..11], b"MSWIN4.1");
        assert_eq!(read_u16(boot, 11), 512);
        assert_eq!(boot[13], 1);
        assert_eq!(read_u16(boot, 14), 32);
        assert_eq!(boot[16], 2);
        assert_eq!(read_u16(boot, 17), 0);
        assert_eq!(read_u16(boot, 19), 0);
        assert_eq!(boot[21], 0xF8);
        assert_eq!(read_u16(boot, 22), 0);
        assert_eq!(read_u16(boot, 24), 63);
        assert_eq!(read_u16(boot, 26), 255);
        assert_eq!(read_u32(boot, 28), (PART_OFFSET / 512) as u32);
        assert_eq!(read_u32(boot, 32), (PART_BYTES / 512) as u32);
        assert_eq!(read_u16(boot, 40), 0);
        assert_eq!(read_u16(boot, 42), 0);
        assert_eq!(read_u32(boot, 44), 2);
        assert_eq!(read_u16(boot, 48), 1);
        assert_eq!(read_u16(boot, 50), 6);
        assert_eq!(boot[64], 0x80);
        assert_eq!(boot[66], 0x29);
        assert_ne!(read_u32(boot, 67), 0);
        assert_eq!(&boot[71..82], b"DATA1      ");
        assert_eq!(&boot[82..90], b"FAT32   ");
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);

        let layout = plan_layout(PART_BYTES, SECTOR).unwrap();
        assert_eq!(read_u32(boot, 36), layout.fat_sectors as u32);
        assert!(layout.cluster_count >= MIN_CLUSTERS);

        let fsinfo = &partition[SECTOR as usize..2 * SECTOR as usize];
        assert_eq!(read_u32(fsinfo, 0), 0x4161_5252);
        assert_eq!(read_u32(fsinfo, 484), 0x6141_7272);
        assert_eq!(read_u32(fsinfo, 488), (layout.cluster_count - 1) as u32);
        assert_eq!(read_u32(fsinfo, 492), 3);
        assert_eq!(read_u32(fsinfo, 508), 0xAA55_0000);

        let backup_boot = &partition
            [(BACKUP_BOOT_SECTOR * 512) as usize..((BACKUP_BOOT_SECTOR + 1) * 512) as usize];
        assert_eq!(backup_boot, boot);
        let backup_fsinfo = &partition
            [(BACKUP_FSINFO_SECTOR * 512) as usize..((BACKUP_FSINFO_SECTOR + 1) * 512) as usize];
        assert_eq!(backup_fsinfo, fsinfo);

        let fat1_start = (RESERVED_SECTORS * 512) as usize;
        let fat2_start = ((RESERVED_SECTORS + layout.fat_sectors) * 512) as usize;
        let fat_bytes = (layout.fat_sectors * 512) as usize;
        let fat1 = &partition[fat1_start..fat1_start + fat_bytes];
        let fat2 = &partition[fat2_start..fat2_start + fat_bytes];
        assert_eq!(fat1, fat2);
        assert_eq!(read_u32(fat1, 0), 0x0FFF_FFF8);
        assert_eq!(read_u32(fat1, 4), 0x0FFF_FFFF);
        assert_eq!(read_u32(fat1, 8), 0x0FFF_FFFF);
        assert_eq!(read_u32(fat1, 12), 0);

        let root_start = (layout.data_start_sector * 512) as usize;
        assert!(
            partition[root_start..root_start + 512]
                .iter()
                .all(|byte| *byte == 0)
        );
        // Un formateo rapido no toca los datos mas alla del cluster raiz.
        assert!(
            partition[root_start + 512..]
                .iter()
                .all(|byte| *byte == 0xA5)
        );
    }

    #[test]
    fn formateo_completo_pone_a_cero_el_resto_de_la_particion() {
        let mut cursor = image();
        format(
            &mut cursor,
            PART_OFFSET,
            PART_BYTES,
            SECTOR,
            Some("FULL"),
            false,
        )
        .unwrap();

        let bytes = cursor.into_inner();
        let offset = PART_OFFSET as usize;
        let partition = &bytes[offset..offset + PART_BYTES as usize];
        assert!(bytes[..offset].iter().all(|byte| *byte == 0xA5));
        assert!(
            bytes[offset + PART_BYTES as usize..]
                .iter()
                .all(|byte| *byte == 0xA5)
        );
        assert_eq!(&partition[71..82], b"FULL       ");
        let layout = plan_layout(PART_BYTES, SECTOR).unwrap();
        let data_after_root =
            (layout.data_start_sector + layout.sectors_per_cluster) as usize * 512;
        assert!(partition[data_after_root..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn etiqueta_por_defecto_y_normalizacion() {
        assert_eq!(normalize_label(None).unwrap(), *b"NO NAME    ");
        assert_eq!(normalize_label(Some("mix-1")).unwrap(), *b"MIX-1      ");
        assert!(matches!(normalize_label(Some("")), Err(Error::Usage(_))));
        assert!(matches!(
            normalize_label(Some("doce letras!")),
            Err(Error::Usage(_))
        ));
        assert!(matches!(normalize_label(Some("AÑO")), Err(Error::Usage(_))));
    }

    #[test]
    fn planifica_geometrias_validas_y_rechaza_tamanos_extremos() {
        let small = plan_layout(PART_BYTES, 512).unwrap();
        assert_eq!(small.sectors_per_cluster, 1);
        assert!(small.cluster_count >= MIN_CLUSTERS);
        assert!(small.cluster_count <= MAX_CLUSTERS);
        assert_eq!(
            small.data_start_sector + small.cluster_count,
            small.total_sectors
        );

        let medium = plan_layout(200 * MIB, 512).unwrap();
        assert_eq!(medium.sectors_per_cluster, 4);
        assert!(medium.cluster_count >= MIN_CLUSTERS);

        let four_kn = plan_layout(300 * MIB, 4096).unwrap();
        assert_eq!(four_kn.sectors_per_cluster, 1);
        assert!(four_kn.cluster_count >= MIN_CLUSTERS);

        assert!(matches!(plan_layout(16 * MIB, 512), Err(Error::Message(_))));
        assert!(matches!(
            plan_layout(200 * MIB, 4096),
            Err(Error::Message(_))
        ));
        assert!(matches!(
            plan_layout(2 * 1024 * GIB, 512),
            Err(Error::Message(_))
        ));
        assert!(matches!(
            plan_layout(40 * MIB, 8192),
            Err(Error::Message(_))
        ));
        assert!(matches!(
            plan_layout(40 * MIB + 1, 512),
            Err(Error::Message(_))
        ));
    }

    #[test]
    fn escribe_bpb_con_sector_de_4096_en_volumen_suficiente() {
        // 300 MiB con sectores de 4 KiB: el minimo de clusters se cumple con
        // clusters de un sector, y el arranque sigue teniendo la firma en 510.
        let mut cursor = Cursor::new(vec![0u8; 300 * 1024 * 1024]);
        format(
            &mut cursor,
            0,
            300 * 1024 * 1024,
            4096,
            Some("FOURKN"),
            true,
        )
        .unwrap();
        let bytes = cursor.into_inner();
        assert_eq!(read_u16(&bytes, 11), 4096);
        assert_eq!(&bytes[71..82], b"FOURKN     ");
        assert_eq!(&bytes[510..512], &[0x55, 0xAA]);
        assert_eq!(read_u16(&bytes, 48), 1);
        // El FSInfo vive en el sector logico 1, a 4096 bytes.
        assert_eq!(read_u32(&bytes, 4096), 0x4161_5252);
    }
}
