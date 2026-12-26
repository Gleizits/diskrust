//! Operaciones de escritura sobre un disco ya abierto.
//!
//! Este módulo orquesta las mutaciones de alto nivel (`clean`, `convert`,
//! `create partition primary` y `delete partition`) sin saber si el origen es
//! una imagen o un dispositivo de bloque. Recibe cualquier `Read + Write +
//! Seek` para poder probarse con imágenes en memoria.

use std::io::{Read, Seek, SeekFrom, Write};

use uuid::Uuid;

use crate::error::{Error, Result};
use crate::model::{Partition, Scheme, TableState};
use crate::partition::gpt::{self, STANDARD_ENTRY_COUNT};
use crate::partition::mbr;
use crate::partition::{find_free_gap, read_partition_table};

/// Tamaño de cada extremo que se borra en un `clean` normal (1 MiB), suficiente
/// para eliminar MBR, GPT primario y GPT de respaldo.
const WIPE_BYTES: u64 = 1024 * 1024;
const ZERO_CHUNK: usize = 64 * 1024;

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

/// Crea una partición primaria en el primer hueco libre alineado.
///
/// El tamaño por defecto (sin `size=`) es todo el hueco disponible. En GPT se
/// usa el tipo Microsoft Basic Data; en MBR el tipo 0x07. Requiere que el
/// disco ya tenga una tabla GPT o MBR (por ejemplo, tras `convert`).
pub fn create_primary<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    if size_bytes == Some(0) {
        return Err(Error::Usage(
            "Partition size must be greater than zero.".to_string(),
        ));
    }

    match read_partition_table(reader, total_size, sector_size)? {
        TableState::Present(table) => match table.scheme {
            Scheme::Gpt => create_gpt_primary(reader, total_size, sector_size, &table, size_bytes),
            Scheme::Mbr => mbr::create_primary(reader, total_size, sector_size, &table, size_bytes),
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

fn zero_range<R: Write + Seek>(writer: &mut R, offset: u64, length: u64) -> Result<()> {
    if length == 0 {
        return Ok(());
    }
    writer.seek(SeekFrom::Start(offset))?;
    let zeros = vec![0u8; ZERO_CHUNK];
    let mut remaining = length;
    while remaining > 0 {
        let chunk = remaining.min(ZERO_CHUNK as u64) as usize;
        writer.write_all(&zeros[..chunk])?;
        remaining -= chunk as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crate::model::PartitionTable;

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

        let partition = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(partition.offset_bytes, MIB);
        assert_eq!(partition.size_bytes, MIB);

        let error = convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("not empty")));
    }

    #[test]
    fn crea_y_borra_particiones_gpt_con_primer_hueco() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Gpt).unwrap();

        let first = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(first.offset_bytes, MIB);
        assert_eq!(first.type_name, "Microsoft Basic Data");

        let second = create_primary(&mut image, IMAGE_BYTES, SECTOR, None).unwrap();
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
        let third = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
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

        delete_partition(&mut image, IMAGE_BYTES, SECTOR, 1, true).unwrap();
        assert!(present_table(&mut image).partitions.is_empty());
    }

    #[test]
    fn crea_primarias_mbr_y_respeta_el_limite_de_cuatro() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();

        let first = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(first.offset_bytes, MIB);
        assert_eq!(first.type_id, "0x07");

        let second = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(2 * MIB)).unwrap();
        assert_eq!(second.number, 2);
        assert_eq!(second.offset_bytes, 2 * MIB);

        // Hueco entre la segunda partición y el final reutiliza el resto.
        let third = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(third.number, 3);
        assert_eq!(third.offset_bytes, 4 * MIB);
        let fourth = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(fourth.number, 4);

        let error = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("maximum of 4")));

        delete_partition(&mut image, IMAGE_BYTES, SECTOR, 2, false).unwrap();
        let reused = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
        assert_eq!(reused.number, 2);
        assert_eq!(reused.offset_bytes, 2 * MIB);
    }

    #[test]
    fn clean_borra_tabla_y_clean_all_borra_todo() {
        let mut image = empty_image();
        convert(&mut image, IMAGE_BYTES, SECTOR, Scheme::Mbr).unwrap();
        create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap();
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
        let error = create_primary(&mut image, IMAGE_BYTES, SECTOR, Some(MIB)).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("no partition table")));
    }
}
