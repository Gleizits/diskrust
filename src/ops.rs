//! Operaciones de escritura sobre un disco ya abierto.
//!
//! Este módulo orquesta las mutaciones de alto nivel (`clean`, `convert`,
//! `create partition primary|extended|logical`, `delete partition`, `format`,
//! `active`, `inactive` y `set id`) sin saber si el origen es una imagen o un
//! dispositivo de bloque. Recibe cualquier `Read + Write + Seek` para poder
//! probarse con imágenes en memoria.

use std::io::{Read, Seek, Write};

use uuid::Uuid;

use crate::error::{Error, Result};
use crate::fs::fat32;
use crate::model::{FileSystem, Partition, PartitionKind, Scheme, TableState};
use crate::partition::gpt::{self, STANDARD_ENTRY_COUNT};
use crate::partition::mbr;
use crate::partition::{find_free_gap, read_partition_table, zero_range};

/// Tamaño de cada extremo que se borra en un `clean` normal (1 MiB), suficiente
/// para eliminar MBR, GPT primario y GPT de respaldo.
const WIPE_BYTES: u64 = 1024 * 1024;

const GPT_DEFAULT_TYPE: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const GPT_DEFAULT_TYPE_NAME: &str = "Microsoft Basic Data";
const ALIGN_BYTES: u64 = 1024 * 1024;

/// Borra la tabla de particiones del disco.
///
/// `clean` sin `all` pone a cero el primer y el último MiB (o todo el disco si
/// es muy pequeño). `clean all` pone a cero el disco completo.
pub fn clean<R: Read + Write + Seek>(reader: &mut R, total_size: u64, all: bool) -> Result<()> {
    if all || total_size <= WIPE_BYTES.saturating_mul(2) {
        zero_range(reader, 0, total_size)?;
    } else {
        zero_range(reader, 0, WIPE_BYTES)?;
        zero_range(reader, total_size - WIPE_BYTES, WIPE_BYTES)?;
    }
    Ok(())
}

/// Convierte un disco sin particiones a GPT o MBR.
///
/// Si existe una tabla con particiones se rechaza la operación para no perder
/// datos de forma implícita; el usuario debe ejecutar `clean` primero.
pub fn convert<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    scheme: Scheme,
) -> Result<()> {
    let state = read_partition_table(reader, total_size, sector_size)?;
    if let TableState::Present(table) = &state
        && !table.partitions.is_empty()
    {
        return Err(Error::Message(
            "The disk is not empty. Use 'clean' before converting it.".to_string(),
        ));
    }

    // Se eliminan restos de la tabla anterior (por ejemplo, el GPT de respaldo
    // al convertir de GPT a MBR) antes de escribir la nueva.
    clean(reader, total_size, false)?;

    match scheme {
        Scheme::Gpt => gpt::write_gpt(reader, total_size, sector_size, Uuid::new_v4(), &[]),
        Scheme::Mbr => mbr::format_mbr(reader, total_size, sector_size),
    }
}

/// Crea una partición primaria, extendida o lógica en el primer hueco libre.
///
/// El tamaño por defecto (sin `size=`) es todo el hueco disponible. En GPT se
/// usa el tipo Microsoft Basic Data y solo se admiten primarias. En MBR las
/// primarias usan 0x07, el contenedor extendido 0x0F y las lógicas 0x07 dentro
/// de la cadena EBR (numeradas desde 5). Requiere que el disco ya tenga una
/// tabla GPT o MBR (por ejemplo, tras `convert`).
pub fn create_partition<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    kind: PartitionKind,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    if size_bytes == Some(0) {
        return Err(Error::Usage(
            "Partition size must be greater than zero.".to_string(),
        ));
    }

    match read_partition_table(reader, total_size, sector_size)? {
        TableState::Present(table) => match table.scheme {
            Scheme::Gpt => match kind {
                PartitionKind::Primary => {
                    create_gpt_primary(reader, total_size, sector_size, &table, size_bytes)
                }
                PartitionKind::Extended | PartitionKind::Logical => Err(Error::Message(
                    "Extended and logical partitions are only supported on MBR disks.".to_string(),
                )),
            },
            Scheme::Mbr => match kind {
                PartitionKind::Primary => {
                    mbr::create_primary(reader, total_size, sector_size, &table, size_bytes)
                }
                PartitionKind::Extended => {
                    mbr::create_extended(reader, total_size, sector_size, &table, size_bytes)
                }
                PartitionKind::Logical => {
                    mbr::create_logical(reader, total_size, sector_size, &table, size_bytes)
                }
            },
        },
        TableState::Absent => Err(Error::Message(
            "The selected disk has no partition table. Use 'convert gpt' or 'convert mbr' first."
                .to_string(),
        )),
        TableState::Unavailable(reason) => Err(Error::Message(format!(
            "cannot read the partition table: {reason}"
        ))),
    }
}

/// Borra una partición del disco.
///
/// En GPT una partición con el atributo de "requerida" (bit 0) solo se borra
/// si `allow_protected` es verdadero (`delete partition override`). En MBR se
/// admite borrar primarias, lógicas y el contenedor extendido.
pub fn delete_partition<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    number: u32,
    allow_protected: bool,
) -> Result<()> {
    let table = match read_partition_table(reader, total_size, sector_size)? {
        TableState::Present(table) => table,
        TableState::Absent => return Err(Error::PartitionNotFound(number)),
        TableState::Unavailable(reason) => {
            return Err(Error::Message(format!(
                "cannot read the partition table: {reason}"
            )));
        }
    };
    let target = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .ok_or(Error::PartitionNotFound(number))?;

    if table.scheme == Scheme::Gpt && target.attributes.unwrap_or(0) & 1 != 0 && !allow_protected {
        return Err(Error::Message(
            "The selected partition is protected. Use 'delete partition override' to delete it."
                .to_string(),
        ));
    }

    match table.scheme {
        Scheme::Gpt => {
            let remaining: Vec<Partition> = table
                .partitions
                .iter()
                .filter(|partition| partition.number != number)
                .cloned()
                .collect();
            let disk_guid = parse_disk_guid(table.disk_id.as_deref())?;
            gpt::write_gpt(reader, total_size, sector_size, disk_guid, &remaining)
        }
        Scheme::Mbr => mbr::delete_partition(reader, total_size, sector_size, &table, number),
    }
}

/// Formatea una partición existente con el sistema de archivos indicado.
///
/// La operación solo escribe dentro de los límites de la partición y no
/// modifica la tabla de particiones. No se permite formatear el contenedor
/// extendido de un esquema MBR, pero sí una partición lógica individual.
pub fn format_partition<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    number: u32,
    filesystem: FileSystem,
    label: Option<&str>,
    quick: bool,
) -> Result<()> {
    let table = read_table_with_partition(reader, total_size, sector_size, number)?;
    let partition = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .expect("la tabla contiene la partición solicitada");
    if partition.container {
        return Err(Error::Message(format!(
            "Partition {number} is an extended partition container and cannot be formatted."
        )));
    }
    if partition.size_bytes == 0 {
        return Err(Error::Message(format!(
            "Partition {number} has no space to format."
        )));
    }
    let end = partition
        .offset_bytes
        .checked_add(partition.size_bytes)
        .ok_or_else(|| Error::Message("partition range overflows".to_string()))?;
    if end > total_size {
        return Err(Error::Message(format!(
            "Partition {number} extends beyond the end of the disk."
        )));
    }

    match filesystem {
        FileSystem::Fat32 => fat32::format(
            reader,
            partition.offset_bytes,
            partition.size_bytes,
            sector_size,
            label,
            quick,
        ),
    }
}

/// Marca o desmarca una partición primaria MBR como arrancable.
///
/// Como en DiskPart, `active`/`inactive` solo se admiten en discos MBR con
/// particiones primarias (no en GPT, lógicas ni contenedores extendidos). Al
/// activar una partición se limpia el indicador de cualquier otra primaria
/// para dejar un único activo.
pub fn set_active<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    number: u32,
    active: bool,
) -> Result<()> {
    let table = read_table_with_partition(reader, total_size, sector_size, number)?;
    match table.scheme {
        Scheme::Gpt => Err(Error::Message(
            "The active and inactive commands are only supported on MBR disks.".to_string(),
        )),
        Scheme::Mbr => mbr::set_active(reader, sector_size, &table, number, active),
    }
}

/// Cambia el identificador de tipo de una partición.
///
/// En GPT `id` debe ser un GUID de tipo válido y no nulo; las particiones con
/// el atributo de "requerida" (bit 0) exigen `allow_protected` (`override`).
/// En MBR `id` es un código hexadecimal de uno o dos dígitos, con prefijo
/// `0x` opcional (por ejemplo `07` o `0x0C`).
pub fn set_partition_id<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    number: u32,
    id: &str,
    allow_protected: bool,
) -> Result<()> {
    let mut table = read_table_with_partition(reader, total_size, sector_size, number)?;
    let target = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .expect("la tabla contiene la partición solicitada")
        .clone();

    match table.scheme {
        Scheme::Gpt => {
            if target.attributes.unwrap_or(0) & 1 != 0 && !allow_protected {
                return Err(Error::Message(
                    "The selected partition is protected. Use 'set id=<id> override' to change its type."
                        .to_string(),
                ));
            }
            let guid = Uuid::parse_str(id.trim())
                .map_err(|_| Error::Message(format!("Invalid GPT partition type GUID '{id}'.")))?;
            if guid.is_nil() {
                return Err(Error::Message(
                    "GPT partition type GUID cannot be all zeros.".to_string(),
                ));
            }
            let canonical = guid.to_string();
            let type_name = gpt::gpt_type_name(&canonical).to_string();
            for partition in &mut table.partitions {
                if partition.number == number {
                    partition.type_id = canonical.clone();
                    partition.type_name = type_name.clone();
                    break;
                }
            }
            let disk_guid = parse_disk_guid(table.disk_id.as_deref())?;
            gpt::write_gpt(
                reader,
                total_size,
                sector_size,
                disk_guid,
                &table.partitions,
            )
        }
        Scheme::Mbr => {
            let kind = parse_mbr_type(id)?;
            mbr::set_partition_type(reader, total_size, sector_size, &table, number, kind)
        }
    }
}

fn read_table_with_partition<R: Read + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    number: u32,
) -> Result<crate::model::PartitionTable> {
    let table = match read_partition_table(reader, total_size, sector_size)? {
        TableState::Present(table) => table,
        TableState::Absent => return Err(Error::PartitionNotFound(number)),
        TableState::Unavailable(reason) => {
            return Err(Error::Message(format!(
                "cannot read the partition table: {reason}"
            )));
        }
    };
    if !table
        .partitions
        .iter()
        .any(|partition| partition.number == number)
    {
        return Err(Error::PartitionNotFound(number));
    }
    Ok(table)
}

fn parse_mbr_type(text: &str) -> Result<u8> {
    let trimmed = text.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 2 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::Message(format!(
            "Invalid MBR partition type '{text}'. Use a hexadecimal code such as 0x07."
        )));
    }
    u8::from_str_radix(hex, 16)
        .map_err(|_| Error::Message(format!("Invalid MBR partition type '{text}'.")))
}

fn create_gpt_primary<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &crate::model::PartitionTable,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    let sector = u64::from(sector_size);
    let (first_usable, last_usable) = gpt::standard_usable_range(total_size, sector_size)?;

    let mut occupied = vec![false; STANDARD_ENTRY_COUNT as usize];
    let mut reservations = Vec::with_capacity(table.partitions.len());
    for partition in &table.partitions {
        if partition.number >= 1 && partition.number <= STANDARD_ENTRY_COUNT {
            occupied[(partition.number - 1) as usize] = true;
        }
        let start = partition.offset_bytes / sector;
        let sectors = partition.size_bytes / sector;
        reservations.push((start, start.saturating_add(sectors)));
    }
    let Some(slot) = occupied.iter().position(|used| !used) else {
        return Err(Error::Message(format!(
            "The disk already has the maximum number of GPT partitions ({STANDARD_ENTRY_COUNT})."
        )));
    };

    let region_start = first_usable;
    let region_end = last_usable + 1;
    let align_lba = choose_alignment(region_start, region_end, sector_size);
    let (start_lba, sectors) = find_free_gap(
        &reservations,
        region_start,
        region_end,
        align_lba,
        sector_size,
        size_bytes,
    )?
    .ok_or_else(|| {
        Error::Message(
            "There is not enough free space on the selected disk to create a partition."
                .to_string(),
        )
    })?;

    let partition = Partition {
        number: (slot + 1) as u32,
        type_name: GPT_DEFAULT_TYPE_NAME.to_string(),
        type_id: GPT_DEFAULT_TYPE.to_string(),
        size_bytes: sectors * sector,
        offset_bytes: start_lba * sector,
        bootable: false,
        name: None,
        unique_id: Some(Uuid::new_v4().to_string()),
        attributes: Some(0),
        logical: false,
        container: false,
    };

    let mut partitions = table.partitions.clone();
    partitions.push(partition.clone());
    let disk_guid = parse_disk_guid(table.disk_id.as_deref())?;
    gpt::write_gpt(reader, total_size, sector_size, disk_guid, &partitions)?;
    Ok(partition)
}

fn parse_disk_guid(disk_id: Option<&str>) -> Result<Uuid> {
    match disk_id {
        Some(text) => Uuid::parse_str(text)
            .map_err(|_| Error::Message(format!("invalid GPT disk GUID '{text}'"))),
        None => Ok(Uuid::new_v4()),
    }
}

fn choose_alignment(region_start: u64, region_end: u64, sector_size: u32) -> u64 {
    let preferred = (ALIGN_BYTES / u64::from(sector_size)).max(1);
    if region_end.saturating_sub(region_start) < preferred {
        1
    } else {
        preferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crate::model::{FileSystem, PartitionTable};

    const SECTOR: u32 = 512;
    const IMAGE_BYTES: u64 = 16 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;

    fn empty_image() -> Cursor<Vec<u8>> {
        Cursor::new(vec![0u8; IMAGE_BYTES as usize])
    }

    fn read_table(cursor: &mut Cursor<Vec<u8>>) -> TableState {
        read_partition_table(cursor, IMAGE_BYTES, SECTOR).unwrap()
    }

    fn present_table(cursor: &mut Cursor<Vec<u8>>) -> PartitionTable {
        match read_table(cursor) {
            TableState::Present(table) => table,
            other => panic!("se esperaba tabla presente, llegó {other:?}"),
        }
    }

    #[test]
    fn convert_crea_gpt_valido_y_rechaza_discos_con_particiones() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();
        assert!(matches!(
            read_table(&mut image),
            TableState::Present(table) if table.scheme == Scheme::Gpt && table.partitions.is_empty()
        ));

        let partition = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(partition.offset_bytes, MIB);
        assert_eq!(partition.size_bytes, MIB);

        let error = convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("not empty")));
    }

    #[test]
    fn crea_y_borra_particiones_gpt_con_primer_hueco() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();

        let first = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(first.offset_bytes, MIB);
        assert_eq!(first.type_name, "Microsoft Basic Data");

        let second = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            None,
        )
        .unwrap();
        assert_eq!(second.number, 2);
        assert_eq!(second.offset_bytes, 2 * MIB);
        assert_eq!(second.offset_bytes + second.size_bytes, 16 * MIB - 33 * 512);

        let table = present_table(&mut image);
        assert_eq!(table.partitions.len(), 2);

        delete_partition(&mut image, IMAGE_BYTES, SECTOR, 1, false).unwrap();
        let table = present_table(&mut image);
        assert_eq!(table.partitions.len(), 1);
        assert_eq!(table.partitions[0].number, 2);

        // El número 1 queda libre y se reutiliza en la siguiente creación.
        let third = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(third.number, 1);
        assert_eq!(third.offset_bytes, MIB);
    }

    #[test]
    fn gpt_protegida_exige_override() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();

        let mut table = present_table(&mut image);
        let partition = Partition {
            number: 1,
            type_name: "EFI System".to_string(),
            type_id: "c12a7328-f81f-11d2-ba4b-00a0c93ec93b".to_string(),
            size_bytes: MIB,
            offset_bytes: MIB,
            bootable: false,
            name: Some("EFI".to_string()),
            unique_id: Some(Uuid::new_v4().to_string()),
            attributes: Some(1),
            logical: false,
            container: false,
        };
        table.partitions.push(partition);
        let guid = parse_disk_guid(table.disk_id.as_deref()).unwrap();
        gpt::write_gpt(&mut image, IMAGE_BYTES, SECTOR, guid, &table.partitions).unwrap();

        let error = delete_partition(&mut image, IMAGE_BYTES, SECTOR, 1, false).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("protected")));
        assert_eq!(present_table(&mut image).partitions.len(), 1);

        let error = set_partition_id(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            1,
            "0fc63daf-8483-4772-8e79-3d69d8477de4",
            false,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("protected")));
        set_partition_id(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            1,
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            true,
        )
        .unwrap();
        let table = present_table(&mut image);
        assert_eq!(table.partitions[0].type_name, "Linux Filesystem");
        assert_eq!(
            table.partitions[0].type_id,
            "0fc63daf-8483-4772-8e79-3d69d8477de4"
        );
        assert_eq!(table.partitions[0].attributes, Some(1));

        delete_partition(&mut image, IMAGE_BYTES, SECTOR, 1, true).unwrap();
        assert!(present_table(&mut image).partitions.is_empty());
    }

    #[test]
    fn cambia_tipo_gpt_y_rechaza_guids_invalidos() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();
        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();

        set_partition_id(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            1,
            "0fc63daf-8483-4772-8e79-3d69d8477de4",
            false,
        )
        .unwrap();
        let table = present_table(&mut image);
        assert_eq!(table.partitions[0].type_name, "Linux Filesystem");
        assert_eq!(
            table.partitions[0].type_id,
            "0fc63daf-8483-4772-8e79-3d69d8477de4"
        );

        for invalid in ["not-a-guid", "00000000-0000-0000-0000-000000000000"] {
            let error =
                set_partition_id(&mut image, IMAGE_BYTES, SECTOR, 1, invalid, false).unwrap_err();
            assert!(matches!(error, Error::Message(_)));
        }
        let error = set_partition_id(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            99,
            "0fc63daf-8483-4772-8e79-3d69d8477de4",
            false,
        )
        .unwrap_err();
        assert!(matches!(error, Error::PartitionNotFound(99)));
    }

    #[test]
    fn activa_y_desactiva_una_primaria_mbr_de_forma_exclusiva() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();
        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();

        set_active(&mut image, IMAGE_BYTES, SECTOR, 1, true).unwrap();
        let table = present_table(&mut image);
        assert!(table.partitions[0].bootable);
        assert!(!table.partitions[1].bootable);

        set_active(&mut image, IMAGE_BYTES, SECTOR, 2, true).unwrap();
        let table = present_table(&mut image);
        assert!(!table.partitions[0].bootable);
        assert!(table.partitions[1].bootable);

        set_active(&mut image, IMAGE_BYTES, SECTOR, 1, true).unwrap();
        set_active(&mut image, IMAGE_BYTES, SECTOR, 1, false).unwrap();
        let table = present_table(&mut image);
        assert!(table.partitions.iter().all(|partition| !partition.bootable));

        let mut gpt = empty_image();
        convert(&mut gpt, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();
        create_partition(
            &mut gpt,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        let error = set_active(&mut gpt, IMAGE_BYTES, SECTOR, 1, true).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("MBR")));
    }

    #[test]
    fn cambia_tipos_mbr_de_primarias_y_logicas() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();
        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();

        set_partition_id(&mut image, IMAGE_BYTES, SECTOR, 1, "0x0C", false).unwrap();
        let table = present_table(&mut image);
        assert_eq!(table.partitions[0].type_id, "0x0C");

        let error = set_partition_id(&mut image, IMAGE_BYTES, SECTOR, 1, "EE", false).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("0xEE")));
        let error = set_partition_id(&mut image, IMAGE_BYTES, SECTOR, 1, "0F", false).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("extended")));
        let error = set_partition_id(&mut image, IMAGE_BYTES, SECTOR, 1, "xyz", false).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("Invalid MBR")));
    }

    #[test]
    fn formatea_fat32_en_una_particion_existente() {
        let bytes = 40 * MIB;
        let mut image = Cursor::new(vec![0u8; bytes as usize]);
        convert(&mut image, bytes, SECTOR, Scheme::Gpt).unwrap();
        let partition = create_partition(
            &mut image,
            bytes,
            SECTOR,
            PartitionKind::Primary,
            Some(36 * MIB),
        )
        .unwrap();
        format_partition(
            &mut image,
            bytes,
            SECTOR,
            partition.number,
            FileSystem::Fat32,
            Some("Data"),
            true,
        )
        .unwrap();

        let raw = image.get_ref();
        let start = partition.offset_bytes as usize;
        assert_eq!(&raw[start + 510..start + 512], &[0x55, 0xAA]);
        assert_eq!(&raw[start + 71..start + 82], b"DATA       ");
        assert_eq!(&raw[start + 82..start + 90], b"FAT32   ");

        let error = format_partition(&mut image, bytes, SECTOR, 99, FileSystem::Fat32, None, true)
            .unwrap_err();
        assert!(matches!(error, Error::PartitionNotFound(99)));
    }

    #[test]
    fn crea_primarias_mbr_y_respeta_el_limite_de_cuatro() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();

        let first = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(first.offset_bytes, MIB);
        assert_eq!(first.type_id, "0x07");

        let second = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(2 * MIB),
        )
        .unwrap();
        assert_eq!(second.number, 2);
        assert_eq!(second.offset_bytes, 2 * MIB);

        // Hueco entre la segunda partición y el final reutiliza el resto.
        let third = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(third.number, 3);
        assert_eq!(third.offset_bytes, 4 * MIB);
        let fourth = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(fourth.number, 4);

        let error = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("maximum of 4")));

        delete_partition(&mut image, IMAGE_BYTES, SECTOR, 2, false).unwrap();
        let reused = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(reused.number, 2);
        assert_eq!(reused.offset_bytes, 2 * MIB);
    }

    #[test]
    fn crea_extendida_y_logicas_mbr_sin_solaparse() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();

        let primary = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert_eq!(primary.number, 1);

        let extended = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Extended,
            Some(8 * MIB),
        )
        .unwrap();
        assert_eq!(extended.number, 2);
        assert_eq!(extended.type_name, "Extended");
        assert_eq!(extended.type_id, "0x0F");
        assert!(extended.container);
        assert_eq!(extended.offset_bytes, 2 * MIB);
        assert_eq!(extended.size_bytes, 8 * MIB);

        let first_logical = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Logical,
            Some(2 * MIB),
        )
        .unwrap();
        assert_eq!(first_logical.number, 5);
        assert_eq!(first_logical.type_name, "Logical");
        assert!(first_logical.logical);
        assert_eq!(first_logical.offset_bytes, 3 * MIB);
        assert_eq!(first_logical.size_bytes, 2 * MIB);

        let second_logical = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Logical,
            None,
        )
        .unwrap();
        assert_eq!(second_logical.number, 6);
        assert_eq!(second_logical.offset_bytes, 6 * MIB);
        assert_eq!(second_logical.size_bytes, 4 * MIB);

        let table = present_table(&mut image);
        assert_eq!(table.partitions.len(), 4);
        let logical_numbers: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .map(|partition| partition.number)
            .collect();
        assert_eq!(logical_numbers, vec![5, 6]);

        let error = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Logical,
            Some(MIB),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("not enough free space")));
    }

    #[test]
    fn valida_extendidas_y_logicas_en_gpt_y_sin_contenedor() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();
        let error = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Logical,
            Some(MIB),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("extended partition first")));

        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Extended,
            Some(4 * MIB),
        )
        .unwrap();
        let error = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Extended,
            Some(MIB),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("already has an extended")));

        let mut gpt = empty_image();
        convert(&mut gpt, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();
        for kind in [PartitionKind::Extended, PartitionKind::Logical] {
            let error =
                create_partition(&mut gpt, IMAGE_BYTES, SECTOR, kind, Some(MIB)).unwrap_err();
            assert!(matches!(error, Error::Message(msg) if msg.contains("MBR")));
        }
    }

    #[test]
    fn clean_borra_tabla_y_clean_all_borra_todo() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();
        create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap();
        assert!(matches!(read_table(&mut image), TableState::Present(_)));

        clean(&mut image, IMAGE_BYTES, false).unwrap();
        assert_eq!(read_table(&mut image), TableState::Absent);
        let bytes = image.into_inner();
        assert!(bytes[..1024 * 1024].iter().all(|byte| *byte == 0));
        assert!(
            bytes[(IMAGE_BYTES - 1024 * 1024) as usize..]
                .iter()
                .all(|byte| *byte == 0)
        );

        let mut small = Cursor::new(vec![0xFFu8; 4096]);
        clean(&mut small, 4096, false).unwrap();
        assert!(small.into_inner().iter().all(|byte| *byte == 0));

        let mut full = Cursor::new(vec![0xFFu8; 4 * 1024 * 1024]);
        clean(&mut full, 4 * 1024 * 1024, true).unwrap();
        assert!(full.into_inner().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn create_sin_tabla_falla_con_mensaje_claro() {
        let mut image = empty_image();
        let error = create_partition(
            &mut image,
            IMAGE_BYTES,
            SECTOR,
            PartitionKind::Primary,
            Some(MIB),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("no partition table")));
    }
}
