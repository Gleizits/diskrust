//! Lector y escritor de tablas MBR (DOS) con soporte para particiones
//! lógicas (EBR).
//!
//! Convenciones:
//! - Las particiones primarias y el contenedor extendido se numeran 1..4
//!   según su ranura en la tabla.
//! - Las particiones lógicas se numeran desde 5, como los dispositivos
//!   `/dev/sda5`, `/dev/sda6`, etc.
//! - El contenedor extendido se marca con `container = true` y no se suma al
//!   espacio usado para no contar dos veces los sectores de sus lógicas.

use std::collections::HashSet;
use std::io::{Read, Seek, Write};

use crate::error::{Error, Result};
use crate::model::{Partition, PartitionTable, Scheme};
use crate::partition::{MBR_BYTES, find_free_gap, read_lba, validate_sector_size, write_at};

const MAX_LOGICAL_PARTITIONS: usize = 128;
const EXTENDED_TYPES: [u8; 3] = [0x05, 0x0F, 0x85];
/// Tipo por defecto para una partición primaria nueva (NTFS/exFAT/HPFS).
const DEFAULT_PRIMARY_TYPE: u8 = 0x07;
/// Tipo por defecto para un contenedor extendido nuevo (extendido LBA).
const DEFAULT_EXTENDED_TYPE: u8 = 0x0F;
/// Tipo usado por DiskRust al encadenar EBRs.
const EBR_LINK_TYPE: u8 = 0x05;
/// Alineación habitual de particiones: 1 MiB.
const ALIGN_BYTES: u64 = 1024 * 1024;

/// Contenido útil de una entrada lógica encontrada en la cadena EBR.
#[derive(Debug, Clone, Copy)]
struct LogicalData {
    start_lba: u64,
    sectors: u64,
    kind: u8,
    bootable: bool,
}

/// Un sector EBR visitado, con su entrada lógica si la tiene.
#[derive(Debug, Clone, Copy)]
struct EbrSlot {
    ebr_lba: u64,
    logical: Option<LogicalData>,
}

/// Indica si el MBR tiene una entrada de tipo 0xEE (GPT protectivo).
pub fn has_protective_entry(mbr: &[u8]) -> bool {
    if mbr.len() < MBR_BYTES {
        return false;
    }
    (0..4).any(|slot| mbr[446 + slot * 16 + 4] == 0xEE)
}

/// Lee un MBR clásico ya validado (firma 55 AA y sin entrada protectiva).
pub fn read_mbr<R: Read + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    sector0: &[u8],
) -> Result<PartitionTable> {
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    if total_lbas == 0 {
        return Err(Error::InvalidPartitionTable("disk is empty".to_string()));
    }

    // Firma de disco: 4 bytes en el desplazamiento 440 del MBR.
    let disk_signature = u32::from_le_bytes(
        sector0[440..444]
            .try_into()
            .expect("el sector 0 tiene al menos 512 bytes"),
    );

    let mut partitions = Vec::new();
    let mut extended_start: Option<u64> = None;

    for slot in 0..4usize {
        let entry = &sector0[446 + slot * 16..446 + (slot + 1) * 16];
        let status = entry[0];
        let kind = entry[4];
        if kind == 0 {
            continue;
        }
        let start_lba = u64::from(u32::from_le_bytes(
            entry[8..12].try_into().expect("entrada MBR de 16 bytes"),
        ));
        let sectors = u64::from(u32::from_le_bytes(
            entry[12..16].try_into().expect("entrada MBR de 16 bytes"),
        ));
        if sectors == 0 {
            continue;
        }

        let end_lba = start_lba.checked_add(sectors).ok_or_else(|| {
            Error::InvalidPartitionTable(format!("MBR partition {slot} overflows"))
        })?;
        if end_lba > total_lbas {
            return Err(Error::InvalidPartitionTable(format!(
                "MBR partition {} extends past the end of the disk",
                slot + 1
            )));
        }

        let is_extended = EXTENDED_TYPES.contains(&kind);
        partitions.push(Partition {
            number: (slot + 1) as u32,
            type_name: if is_extended { "Extended" } else { "Primary" }.to_string(),
            type_id: format!("0x{kind:02X}"),
            size_bytes: sectors * sector,
            offset_bytes: start_lba * sector,
            bootable: status == 0x80,
            name: None,
            unique_id: None,
            attributes: None,
            logical: false,
            container: is_extended,
        });

        // Solo se admite un contenedor extendido; si hay más, se ignoran los
        // siguientes para el encadenamiento de EBR.
        if is_extended && extended_start.is_none() {
            extended_start = Some(start_lba);
        }
    }

    if let Some(extended_lba) = extended_start {
        read_logical_partitions(
            reader,
            total_lbas,
            sector_size,
            extended_lba,
            &mut partitions,
        )?;
    }

    // El contenedor extendido no cuenta como usado: sus datos son las lógicas.
    let used_bytes: u64 = partitions
        .iter()
        .filter(|partition| !partition.container)
        .map(|partition| partition.size_bytes)
        .sum();
    let free_bytes = total_size.saturating_sub(used_bytes);

    let disk_id = if disk_signature == 0 {
        None
    } else {
        Some(format!("0x{disk_signature:08X}"))
    };

    Ok(PartitionTable {
        scheme: Scheme::Mbr,
        disk_id,
        free_bytes,
        partitions,
        notes: Vec::new(),
    })
}

/// Recorre la cadena de EBR desde el inicio del contenedor extendido y
/// devuelve cada EBR visitado. La validación de ciclos y rangos es la misma
/// que usa el lector, pero conservar los EBR permite reescribir la cadena al
/// borrar una partición lógica.
fn read_ebr_slots<R: Read + Seek>(
    reader: &mut R,
    total_lbas: u64,
    sector_size: u32,
    extended_lba: u64,
) -> Result<Vec<EbrSlot>> {
    let mut visited = HashSet::new();
    let mut current_ebr = extended_lba;
    let mut next_number: u32 = 5;
    let mut slots = Vec::new();

    loop {
        if !visited.insert(current_ebr) {
            return Err(Error::InvalidPartitionTable(
                "loop detected in the EBR chain".to_string(),
            ));
        }
        if visited.len() > MAX_LOGICAL_PARTITIONS {
            return Err(Error::InvalidPartitionTable(
                "too many logical partitions".to_string(),
            ));
        }
        if current_ebr >= total_lbas {
            return Err(Error::InvalidPartitionTable(format!(
                "EBR at LBA {current_ebr} lies outside the disk"
            )));
        }

        let ebr = read_lba(reader, current_ebr, sector_size)?;
        if ebr[510] != 0x55 || ebr[511] != 0xAA {
            return Err(Error::InvalidPartitionTable(format!(
                "invalid EBR signature at LBA {current_ebr}"
            )));
        }

        let logical_entry = &ebr[446..462];
        let next_entry = &ebr[462..478];

        let kind = logical_entry[4];
        let sectors = u64::from(u32::from_le_bytes(
            logical_entry[12..16]
                .try_into()
                .expect("entrada EBR de 16 bytes"),
        ));
        let mut logical = None;
        if kind != 0 && sectors > 0 {
            let relative_start = u64::from(u32::from_le_bytes(
                logical_entry[8..12]
                    .try_into()
                    .expect("entrada EBR de 16 bytes"),
            ));
            // La partición lógica se mide desde la posición de su propio EBR.
            let absolute_start = current_ebr.checked_add(relative_start).ok_or_else(|| {
                Error::InvalidPartitionTable("logical partition start overflows".to_string())
            })?;
            let end_lba = absolute_start.checked_add(sectors).ok_or_else(|| {
                Error::InvalidPartitionTable("logical partition end overflows".to_string())
            })?;
            if end_lba > total_lbas {
                return Err(Error::InvalidPartitionTable(format!(
                    "logical partition {next_number} extends past the end of the disk"
                )));
            }

            logical = Some(LogicalData {
                start_lba: absolute_start,
                sectors,
                kind,
                bootable: logical_entry[0] == 0x80,
            });
            next_number = next_number.checked_add(1).ok_or_else(|| {
                Error::InvalidPartitionTable("too many logical partitions".to_string())
            })?;
        }
        slots.push(EbrSlot {
            ebr_lba: current_ebr,
            logical,
        });

        let next_kind = next_entry[4];
        let next_relative = u64::from(u32::from_le_bytes(
            next_entry[8..12]
                .try_into()
                .expect("entrada EBR de 16 bytes"),
        ));
        if next_kind == 0 || next_relative == 0 {
            break;
        }
        // El puntero al siguiente EBR es relativo al inicio de la extendida.
        current_ebr = extended_lba
            .checked_add(next_relative)
            .ok_or_else(|| Error::InvalidPartitionTable("next EBR offset overflows".to_string()))?;
    }

    Ok(slots)
}

/// Convierte los EBR leídos en particiones lógicas numeradas desde 5.
fn read_logical_partitions<R: Read + Seek>(
    reader: &mut R,
    total_lbas: u64,
    sector_size: u32,
    extended_lba: u64,
    partitions: &mut Vec<Partition>,
) -> Result<()> {
    let sector = u64::from(sector_size);
    let slots = read_ebr_slots(reader, total_lbas, sector_size, extended_lba)?;
    let mut next_number: u32 = 5;

    for slot in slots {
        let Some(logical) = slot.logical else {
            continue;
        };
        partitions.push(Partition {
            number: next_number,
            type_name: "Logical".to_string(),
            type_id: format!("0x{:02X}", logical.kind),
            size_bytes: logical.sectors * sector,
            offset_bytes: logical.start_lba * sector,
            bootable: logical.bootable,
            name: None,
            unique_id: None,
            attributes: None,
            logical: true,
            container: false,
        });
        next_number = next_number.checked_add(1).ok_or_else(|| {
            Error::InvalidPartitionTable("too many logical partitions".to_string())
        })?;
    }

    Ok(())
}

/// Escribe un MBR vacío con firma de arranque y una firma de disco aleatoria.
pub(crate) fn format_mbr<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
) -> Result<()> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    if total_size < sector {
        return Err(Error::Message(
            "disk is too small for an MBR layout".to_string(),
        ));
    }

    let mut boot = vec![0u8; sector_size as usize];
    let random = uuid::Uuid::new_v4();
    let mut signature = u32::from_le_bytes(
        random.as_bytes()[0..4]
            .try_into()
            .expect("UUID has 16 bytes"),
    );
    if signature == 0 {
        signature = 1;
    }
    boot[440..444].copy_from_slice(&signature.to_le_bytes());
    boot[510] = 0x55;
    boot[511] = 0xAA;
    write_at(reader, 0, &boot)?;
    Ok(())
}

/// Marca o desmarca una partición primaria MBR como arrancable.
///
/// Solo se admiten las cuatro ranuras primarias; una lógica o el contenedor
/// extendido se rechazan. Al activar se limpia el bit `0x80` de cualquier otra
/// primaria para que quede un único activo. El resto del sector 0 se conserva.
pub(crate) fn set_active<R: Read + Write + Seek>(
    reader: &mut R,
    sector_size: u32,
    table: &PartitionTable,
    number: u32,
    active: bool,
) -> Result<()> {
    validate_sector_size(sector_size)?;
    let target = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .ok_or(Error::PartitionNotFound(number))?;
    if target.logical || target.container || number > 4 {
        return Err(Error::Message(
            "Only primary partitions can be marked active or inactive.".to_string(),
        ));
    }

    let mut boot = read_lba(reader, 0, sector_size)?;
    if active {
        for slot in 0..4usize {
            let offset = 446 + slot * 16;
            if slot + 1 != number as usize && boot[offset] == 0x80 {
                boot[offset] = 0x00;
            }
        }
    }
    let target_offset = 446 + (number as usize - 1) * 16;
    boot[target_offset] = if active { 0x80 } else { 0x00 };
    write_at(reader, 0, &boot)?;
    Ok(())
}

/// Cambia el código de tipo de una entrada MBR existente.
///
/// En primarias se modifica su entrada del MBR; en el contenedor extendido se
/// conserva la cadena EBR y solo se admite otro código extendido; en lógicas
/// se actualiza la entrada de su propio EBR sin reordenar la cadena.
pub(crate) fn set_partition_type<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &PartitionTable,
    number: u32,
    kind: u8,
) -> Result<()> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    let target = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .ok_or(Error::PartitionNotFound(number))?;
    let requested_extended = EXTENDED_TYPES.contains(&kind);

    if target.logical {
        if kind == 0 || kind == 0xEE || requested_extended {
            return Err(Error::Message(format!(
                "0x{kind:02X} is not a valid type for a logical partition."
            )));
        }
        let extended = table
            .partitions
            .iter()
            .find(|partition| partition.container)
            .ok_or_else(|| {
                Error::InvalidPartitionTable(
                    "logical partition exists without an extended container".to_string(),
                )
            })?;
        let extended_lba = extended.offset_bytes / sector;
        let slots = read_ebr_slots(reader, total_lbas, sector_size, extended_lba)?;
        let index = number
            .checked_sub(5)
            .map(|value| value as usize)
            .ok_or(Error::PartitionNotFound(number))?;
        let slot = slots
            .iter()
            .filter(|slot| slot.logical.is_some())
            .nth(index)
            .ok_or(Error::PartitionNotFound(number))?;
        let mut ebr = read_lba(reader, slot.ebr_lba, sector_size)?;
        ebr[446 + 4] = kind;
        write_at(reader, slot.ebr_lba * sector, &ebr)?;
        return Ok(());
    }

    if number > 4 {
        return Err(Error::PartitionNotFound(number));
    }

    if target.container {
        if !requested_extended {
            return Err(Error::Message(format!(
                "An extended partition must keep an extended type (0x05, 0x0F or 0x85), not 0x{kind:02X}."
            )));
        }
    } else {
        if requested_extended {
            return Err(Error::Message(
                "Cannot change a primary partition to an extended type; create an extended partition instead."
                    .to_string(),
            ));
        }
        if kind == 0 {
            return Err(Error::Message(
                "MBR partition type 0x00 is not valid for an existing partition.".to_string(),
            ));
        }
        if kind == 0xEE {
            return Err(Error::Message(
                "MBR partition type 0xEE is reserved for the GPT protective MBR.".to_string(),
            ));
        }
    }

    let mut boot = read_lba(reader, 0, sector_size)?;
    let offset = 446 + (number as usize - 1) * 16 + 4;
    boot[offset] = kind;
    write_at(reader, 0, &boot)?;
    Ok(())
}

/// Crea una partición primaria MBR en el primer hueco alineado que tenga
/// espacio. Devuelve la partición creada para que el shell pueda enfocarla.
pub(crate) fn create_primary<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &PartitionTable,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    if total_lbas == 0 {
        return Err(Error::Message(
            "disk is too small for an MBR layout".to_string(),
        ));
    }
    if size_bytes == Some(0) {
        return Err(Error::Usage(
            "Partition size must be greater than zero.".to_string(),
        ));
    }

    let mut occupied = [false; 4];
    let mut reservations = Vec::new();
    for partition in &table.partitions {
        if partition.number >= 1 && partition.number <= 4 {
            occupied[(partition.number - 1) as usize] = true;
        }
        if !partition.logical {
            let start = partition.offset_bytes / sector;
            let sectors = partition.size_bytes / sector;
            reservations.push((start, start.saturating_add(sectors)));
        }
    }
    let Some(slot) = occupied.iter().position(|used| !used) else {
        return Err(Error::Message(
            "The disk already has the maximum of 4 primary partitions.".to_string(),
        ));
    };

    // Los campos LBA del MBR son de 32 bits; no se asigna nada más allá de 2 TiB.
    let region_start = 1;
    let region_end = total_lbas.min(1u64 << 32);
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

    let last_lba = start_lba + sectors - 1;
    let mut boot = read_lba(reader, 0, sector_size)?;
    let slot_offset = 446 + slot * 16;
    let entry = &mut boot[slot_offset..slot_offset + 16];
    entry.fill(0);
    entry[0] = 0x00;
    write_chs(&mut entry[1..4], start_lba);
    entry[4] = DEFAULT_PRIMARY_TYPE;
    write_chs(&mut entry[5..8], last_lba);
    entry[8..12].copy_from_slice(&(start_lba as u32).to_le_bytes());
    entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    write_at(reader, 0, &boot)?;

    Ok(Partition {
        number: (slot + 1) as u32,
        type_name: "Primary".to_string(),
        type_id: format!("0x{DEFAULT_PRIMARY_TYPE:02X}"),
        size_bytes: sectors * sector,
        offset_bytes: start_lba * sector,
        bootable: false,
        name: None,
        unique_id: None,
        attributes: None,
        logical: false,
        container: false,
    })
}

/// Crea un contenedor extendido MBR en el primer hueco libre alineado.
///
/// Solo puede existir un contenedor extendido por disco. Se inicializa un EBR
/// vacío y válido al inicio del contenedor para que la tabla siga siendo
/// legible antes de crear particiones lógicas.
pub(crate) fn create_extended<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &PartitionTable,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    if total_lbas == 0 {
        return Err(Error::Message(
            "disk is too small for an MBR layout".to_string(),
        ));
    }
    if size_bytes == Some(0) {
        return Err(Error::Usage(
            "Partition size must be greater than zero.".to_string(),
        ));
    }
    if table.partitions.iter().any(|partition| partition.container) {
        return Err(Error::Message(
            "The disk already has an extended partition.".to_string(),
        ));
    }

    let mut occupied = [false; 4];
    let mut reservations = Vec::new();
    for partition in &table.partitions {
        if partition.number >= 1 && partition.number <= 4 {
            occupied[(partition.number - 1) as usize] = true;
        }
        if !partition.logical {
            let start = partition.offset_bytes / sector;
            let sectors = partition.size_bytes / sector;
            reservations.push((start, start.saturating_add(sectors)));
        }
    }
    let Some(slot) = occupied.iter().position(|used| !used) else {
        return Err(Error::Message(
            "The disk already has the maximum of 4 primary partitions.".to_string(),
        ));
    };

    let region_start = 1;
    let region_end = total_lbas.min(1u64 << 32);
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

    let last_lba = start_lba + sectors - 1;
    let mut boot = read_lba(reader, 0, sector_size)?;
    let slot_offset = 446 + slot * 16;
    let entry = &mut boot[slot_offset..slot_offset + 16];
    entry.fill(0);
    entry[0] = 0x00;
    write_chs(&mut entry[1..4], start_lba);
    entry[4] = DEFAULT_EXTENDED_TYPE;
    write_chs(&mut entry[5..8], last_lba);
    entry[8..12].copy_from_slice(&(start_lba as u32).to_le_bytes());
    entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    write_at(reader, 0, &boot)?;

    // EBR inicial vacío para que la cadena de lógicas sea válida de inmediato.
    let mut ebr = vec![0u8; sector_size as usize];
    ebr[510] = 0x55;
    ebr[511] = 0xAA;
    write_at(reader, start_lba * sector, &ebr)?;

    Ok(Partition {
        number: (slot + 1) as u32,
        type_name: "Extended".to_string(),
        type_id: format!("0x{DEFAULT_EXTENDED_TYPE:02X}"),
        size_bytes: sectors * sector,
        offset_bytes: start_lba * sector,
        bootable: false,
        name: None,
        unique_id: None,
        attributes: None,
        logical: false,
        container: true,
    })
}

/// Crea una partición lógica dentro del contenedor extendido MBR.
///
/// Los datos se alinean cuando el hueco lo permite y cada lógica tiene su EBR
/// propio en la cadena. La primera lógica reutiliza el EBR vacío del inicio
/// del contenedor. Devuelve la partición con numeración desde 5.
pub(crate) fn create_logical<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &PartitionTable,
    size_bytes: Option<u64>,
) -> Result<Partition> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    if total_lbas == 0 {
        return Err(Error::Message(
            "disk is too small for an MBR layout".to_string(),
        ));
    }
    if size_bytes == Some(0) {
        return Err(Error::Usage(
            "Partition size must be greater than zero.".to_string(),
        ));
    }
    let extended = table
        .partitions
        .iter()
        .find(|partition| partition.container)
        .ok_or_else(|| {
            Error::Message(
                "The disk does not have an extended partition. Create an extended partition first."
                    .to_string(),
            )
        })?;
    let extended_lba = extended.offset_bytes / sector;
    let extended_sectors = extended.size_bytes / sector;
    let extended_end = extended_lba
        .checked_add(extended_sectors)
        .ok_or_else(|| Error::InvalidPartitionTable("extended partition overflows".to_string()))?;
    if extended_end > total_lbas {
        return Err(Error::InvalidPartitionTable(
            "extended partition extends past the end of the disk".to_string(),
        ));
    }

    let slots = read_ebr_slots(reader, total_lbas, sector_size, extended_lba)?;
    let mut reservations = Vec::new();
    for slot in &slots {
        reservations.push((slot.ebr_lba, slot.ebr_lba.saturating_add(1)));
        if let Some(logical) = slot.logical {
            reservations.push((
                logical.start_lba,
                logical.start_lba.saturating_add(logical.sectors),
            ));
        }
    }

    let align_lba = choose_alignment(extended_lba, extended_end, sector_size);
    let requested_sectors = size_bytes.map(|bytes| bytes.div_ceil(sector).max(1));

    let reuse_empty_ebr =
        slots.len() == 1 && slots[0].ebr_lba == extended_lba && slots[0].logical.is_none();

    let (number, data_start, data_sectors) = if reuse_empty_ebr {
        let (data_start, data_sectors) = find_aligned_data_gap(
            &reservations,
            extended_lba,
            extended_end,
            align_lba,
            requested_sectors,
        )?
        .ok_or_else(not_enough_space_error)?;
        let relative_start = data_start.checked_sub(extended_lba).ok_or_else(|| {
            Error::InvalidPartitionTable("logical partition precedes its EBR".to_string())
        })?;
        check_ebr_fields(relative_start, data_sectors)?;
        write_ebr(
            reader,
            sector_size,
            sector,
            extended_lba,
            EbrEntry {
                relative_start,
                data_start,
                sectors: data_sectors,
            },
        )?;
        (5, data_start, data_sectors)
    } else {
        let (ebr_lba, data_start, data_sectors) = find_logical_gap(
            &reservations,
            extended_lba,
            extended_end,
            align_lba,
            requested_sectors,
        )?
        .ok_or_else(not_enough_space_error)?;
        let relative_start = data_start.checked_sub(ebr_lba).ok_or_else(|| {
            Error::InvalidPartitionTable("logical partition precedes its EBR".to_string())
        })?;
        let relative_link = ebr_lba.checked_sub(extended_lba).ok_or_else(|| {
            Error::InvalidPartitionTable("new EBR lies before the extended partition".to_string())
        })?;
        check_ebr_fields(relative_start, data_sectors)?;
        if relative_link == 0 || relative_link > u64::from(u32::MAX) {
            return Err(Error::InvalidPartitionTable(
                "new EBR relative offset does not fit in an EBR entry".to_string(),
            ));
        }

        // Primero se escribe el EBR nuevo y luego se enlaza desde el último;
        // así un fallo intermedio deja la cadena anterior intacta.
        write_ebr(
            reader,
            sector_size,
            sector,
            ebr_lba,
            EbrEntry {
                relative_start,
                data_start,
                sectors: data_sectors,
            },
        )?;

        let last = slots.last().ok_or_else(|| {
            Error::InvalidPartitionTable("extended partition has no EBR".to_string())
        })?;
        let last_lba = last.ebr_lba;
        let mut last_ebr = read_lba(reader, last_lba, sector_size)?;
        let link = &mut last_ebr[462..478];
        link.fill(0);
        link[0] = 0x00;
        write_chs(&mut link[1..4], ebr_lba);
        link[4] = EBR_LINK_TYPE;
        write_chs(&mut link[5..8], extended_end.saturating_sub(1));
        link[8..12].copy_from_slice(&(relative_link as u32).to_le_bytes());
        let next_sectors = extended_end
            .saturating_sub(ebr_lba)
            .min(u64::from(u32::MAX));
        link[12..16].copy_from_slice(&(next_sectors as u32).to_le_bytes());
        write_at(reader, last_lba * sector, &last_ebr)?;

        let number = slots.iter().filter(|slot| slot.logical.is_some()).count() as u32 + 5;
        (number, data_start, data_sectors)
    };

    Ok(Partition {
        number,
        type_name: "Logical".to_string(),
        type_id: format!("0x{DEFAULT_PRIMARY_TYPE:02X}"),
        size_bytes: data_sectors * sector,
        offset_bytes: data_start * sector,
        bootable: false,
        name: None,
        unique_id: None,
        attributes: None,
        logical: true,
        container: false,
    })
}

fn not_enough_space_error() -> Error {
    Error::Message(
        "There is not enough free space in the extended partition to create a logical partition."
            .to_string(),
    )
}

fn check_ebr_fields(relative_start: u64, sectors: u64) -> Result<()> {
    if relative_start == 0 || relative_start > u64::from(u32::MAX) {
        return Err(Error::InvalidPartitionTable(
            "logical partition offset does not fit in an EBR entry".to_string(),
        ));
    }
    if sectors == 0 || sectors > u64::from(u32::MAX) {
        return Err(Error::InvalidPartitionTable(
            "logical partition size does not fit in an EBR entry".to_string(),
        ));
    }
    Ok(())
}

struct EbrEntry {
    relative_start: u64,
    data_start: u64,
    sectors: u64,
}

fn write_ebr<R: Write + Seek>(
    reader: &mut R,
    sector_size: u32,
    sector: u64,
    ebr_lba: u64,
    entry: EbrEntry,
) -> Result<()> {
    let mut ebr = vec![0u8; sector_size as usize];
    ebr[510] = 0x55;
    ebr[511] = 0xAA;
    let first = &mut ebr[446..462];
    first[0] = 0x00;
    write_chs(&mut first[1..4], entry.data_start);
    first[4] = DEFAULT_PRIMARY_TYPE;
    write_chs(
        &mut first[5..8],
        entry
            .data_start
            .saturating_add(entry.sectors)
            .saturating_sub(1),
    );
    first[8..12].copy_from_slice(&(entry.relative_start as u32).to_le_bytes());
    first[12..16].copy_from_slice(&(entry.sectors as u32).to_le_bytes());
    write_at(reader, ebr_lba * sector, &ebr)?;
    Ok(())
}

/// Reservas recortadas al rango indicado y ordenadas por inicio.
fn clip_reservations(
    reservations: &[(u64, u64)],
    region_start: u64,
    region_end: u64,
) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = reservations
        .iter()
        .filter_map(|(start, end)| {
            let start = (*start).max(region_start);
            let end = (*end).min(region_end);
            (start < end).then_some((start, end))
        })
        .collect();
    ranges.sort_unstable();
    ranges
}

/// Busca datos alineados en el primer hueco libre sin reservar EBR nuevo
/// (se usa cuando la primera lógica reutiliza el EBR vacío del contenedor).
fn find_aligned_data_gap(
    reservations: &[(u64, u64)],
    region_start: u64,
    region_end: u64,
    align_lba: u64,
    requested_sectors: Option<u64>,
) -> Result<Option<(u64, u64)>> {
    let ranges = clip_reservations(reservations, region_start, region_end);
    let mut cursor = region_start;
    for (start, end) in ranges {
        if cursor < start
            && let Some(found) = try_aligned_gap(cursor, start, align_lba, requested_sectors)
            && found.0 > region_start
        {
            return Ok(Some(found));
        }
        cursor = cursor.max(end);
        if cursor >= region_end {
            return Ok(None);
        }
    }
    if cursor < region_end
        && let Some(found) = try_aligned_gap(cursor, region_end, align_lba, requested_sectors)
    {
        return Ok(Some(found));
    }
    Ok(None)
}

fn try_aligned_gap(
    gap_start: u64,
    gap_end: u64,
    align_lba: u64,
    requested_sectors: Option<u64>,
) -> Option<(u64, u64)> {
    let aligned = gap_start.div_ceil(align_lba).checked_mul(align_lba)?;
    if aligned >= gap_end {
        return None;
    }
    let available = gap_end - aligned;
    let sectors = requested_sectors.unwrap_or(available);
    if sectors == 0 || sectors > available || sectors > u64::from(u32::MAX) {
        return None;
    }
    Some((aligned, sectors))
}

/// Busca un hueco que quepa un EBR y datos lógicos alineados. Si el hueco ya
/// empieza alineado, el EBR ocupa su primer sector y los datos se alinean al
/// siguiente límite; en caso contrario el EBR va justo antes de los datos.
fn find_logical_gap(
    reservations: &[(u64, u64)],
    region_start: u64,
    region_end: u64,
    align_lba: u64,
    requested_sectors: Option<u64>,
) -> Result<Option<(u64, u64, u64)>> {
    let ranges = clip_reservations(reservations, region_start, region_end);
    let mut cursor = region_start;
    for (start, end) in ranges {
        if cursor < start
            && let Some(found) = try_logical_gap(cursor, start, align_lba, requested_sectors)
        {
            return Ok(Some(found));
        }
        cursor = cursor.max(end);
        if cursor >= region_end {
            return Ok(None);
        }
    }
    if cursor < region_end
        && let Some(found) = try_logical_gap(cursor, region_end, align_lba, requested_sectors)
    {
        return Ok(Some(found));
    }
    Ok(None)
}

fn try_logical_gap(
    gap_start: u64,
    gap_end: u64,
    align_lba: u64,
    requested_sectors: Option<u64>,
) -> Option<(u64, u64, u64)> {
    let aligned = gap_start.div_ceil(align_lba).checked_mul(align_lba)?;
    let (ebr_lba, data_start) = if aligned > gap_start {
        (aligned - 1, aligned)
    } else {
        let after = gap_start
            .checked_add(1)?
            .div_ceil(align_lba)
            .checked_mul(align_lba)?;
        (gap_start, after)
    };
    if data_start <= ebr_lba || data_start >= gap_end {
        return None;
    }
    let available = gap_end - data_start;
    let sectors = requested_sectors.unwrap_or(available);
    if sectors == 0 || sectors > available || sectors > u64::from(u32::MAX) {
        return None;
    }
    Some((ebr_lba, data_start, sectors))
}

/// Borra una partición MBR (primaria, contenedor extendido o lógica).
///
/// - Primaria: se limpia su entrada en el MBR.
/// - Contenedor extendido: se limpian todos los EBR de su cadena y la entrada.
/// - Lógica: se reconstruye la cadena EBR sin esa partición y se renumera el
///   resto desde 5, conservando sus datos y ubicaciones.
pub(crate) fn delete_partition<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    table: &PartitionTable,
    number: u32,
) -> Result<()> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    let target = table
        .partitions
        .iter()
        .find(|partition| partition.number == number)
        .ok_or(Error::PartitionNotFound(number))?;

    if target.logical {
        return delete_logical_partition(reader, total_lbas, sector_size, table, number);
    }

    if target.container {
        let extended_lba = target.offset_bytes / sector;
        let slots = read_ebr_slots(reader, total_lbas, sector_size, extended_lba)?;
        let zero = vec![0u8; sector_size as usize];
        for slot in slots {
            write_at(reader, slot.ebr_lba * sector, &zero)?;
        }
    }

    if number <= 4 {
        let mut boot = read_lba(reader, 0, sector_size)?;
        let offset = 446 + (number as usize - 1) * 16;
        boot[offset..offset + 16].fill(0);
        write_at(reader, 0, &boot)?;
        return Ok(());
    }

    Err(Error::PartitionNotFound(number))
}

fn delete_logical_partition<R: Read + Write + Seek>(
    reader: &mut R,
    total_lbas: u64,
    sector_size: u32,
    table: &PartitionTable,
    number: u32,
) -> Result<()> {
    let sector = u64::from(sector_size);
    let extended = table
        .partitions
        .iter()
        .find(|partition| partition.container)
        .ok_or_else(|| {
            Error::InvalidPartitionTable(
                "logical partition exists without an extended container".to_string(),
            )
        })?;
    let extended_lba = extended.offset_bytes / sector;
    let extended_sectors = extended.size_bytes / sector;
    let extended_end = extended_lba.saturating_add(extended_sectors);
    let slots = read_ebr_slots(reader, total_lbas, sector_size, extended_lba)?;

    // Se conserva cada lógica junto con el LBA de su EBR para no perder la
    // posición física al renumerar la cadena.
    let mut logicals: Vec<(u64, LogicalData)> = slots
        .iter()
        .filter_map(|slot| slot.logical.map(|logical| (slot.ebr_lba, logical)))
        .collect();
    let target_index = number.checked_sub(5).map(|value| value as usize);
    let Some(index) = target_index.filter(|index| *index < logicals.len()) else {
        return Err(Error::PartitionNotFound(number));
    };
    logicals.remove(index);

    let old_positions: Vec<u64> = slots.iter().map(|slot| slot.ebr_lba).collect();
    let zero = vec![0u8; sector_size as usize];

    if logicals.is_empty() {
        // Un contenedor extendido sin lógicas conserva un EBR válido y vacío
        // en su inicio para que el lector siga reconociendo la tabla.
        let mut ebr = zero.clone();
        ebr[510] = 0x55;
        ebr[511] = 0xAA;
        write_at(reader, extended_lba * sector, &ebr)?;
        for old in old_positions {
            if old != extended_lba {
                write_at(reader, old * sector, &zero)?;
            }
        }
        return Ok(());
    }

    // La cadena reconstruida siempre empieza en el inicio del contenedor; las
    // demás lógicas conservan su EBR actual.
    let mut positions = Vec::with_capacity(logicals.len());
    for (index, (old_ebr, _)) in logicals.iter().enumerate() {
        positions.push(if index == 0 { extended_lba } else { *old_ebr });
    }
    if positions.iter().any(|position| *position < extended_lba) {
        return Err(Error::InvalidPartitionTable(
            "cannot rebuild EBR chain: EBR lies before the extended partition".to_string(),
        ));
    }

    for (index, (_, logical)) in logicals.iter().enumerate() {
        let ebr_lba = positions[index];
        if logical.start_lba <= ebr_lba {
            return Err(Error::InvalidPartitionTable(
                "cannot rebuild EBR chain: logical partition precedes its EBR".to_string(),
            ));
        }
        let relative_start = logical.start_lba - ebr_lba;
        let relative_sectors = logical.sectors;
        if relative_start > u64::from(u32::MAX) || relative_sectors > u64::from(u32::MAX) {
            return Err(Error::InvalidPartitionTable(
                "logical partition does not fit in an EBR entry".to_string(),
            ));
        }

        let mut ebr = vec![0u8; sector_size as usize];
        ebr[510] = 0x55;
        ebr[511] = 0xAA;
        let first = &mut ebr[446..462];
        first[0] = if logical.bootable { 0x80 } else { 0x00 };
        write_chs(&mut first[1..4], logical.start_lba);
        first[4] = logical.kind;
        write_chs(&mut first[5..8], logical.start_lba + logical.sectors - 1);
        first[8..12].copy_from_slice(&(relative_start as u32).to_le_bytes());
        first[12..16].copy_from_slice(&(relative_sectors as u32).to_le_bytes());

        if index + 1 < logicals.len() {
            let next_ebr = positions[index + 1];
            if next_ebr < extended_lba {
                return Err(Error::InvalidPartitionTable(
                    "cannot rebuild EBR chain: next EBR lies before the extended partition"
                        .to_string(),
                ));
            }
            let next_relative = next_ebr - extended_lba;
            if next_relative == 0 || next_relative > u64::from(u32::MAX) {
                return Err(Error::InvalidPartitionTable(
                    "cannot rebuild EBR chain: invalid next EBR offset".to_string(),
                ));
            }
            let next_sectors = extended_end
                .saturating_sub(next_ebr)
                .min(u64::from(u32::MAX));
            let link = &mut ebr[462..478];
            link[0] = 0x00;
            write_chs(&mut link[1..4], next_ebr);
            link[4] = EBR_LINK_TYPE;
            write_chs(&mut link[5..8], extended_end.saturating_sub(1));
            link[8..12].copy_from_slice(&(next_relative as u32).to_le_bytes());
            link[12..16].copy_from_slice(&(next_sectors as u32).to_le_bytes());
        }

        write_at(reader, ebr_lba * sector, &ebr)?;
    }

    for old in old_positions {
        if !positions.contains(&old) {
            write_at(reader, old * sector, &zero)?;
        }
    }
    Ok(())
}

/// Elige la alineación de 1 MiB salvo que el área utilizable sea más pequeña;
/// en discos de prueba muy pequeños se alinea a un sector para no desperdiciar
/// todo el espacio.
fn choose_alignment(region_start: u64, region_end: u64, sector_size: u32) -> u64 {
    let preferred = (ALIGN_BYTES / u64::from(sector_size)).max(1);
    if region_end.saturating_sub(region_start) < preferred {
        1
    } else {
        preferred
    }
}

/// Convierte un LBA a la dirección CHS de la geometría clásica 255/63. Los
/// valores fuera de rango usan la marca saturada `FE FF FF`.
fn write_chs(target: &mut [u8], lba: u64) {
    const HEADS: u64 = 255;
    const SECTORS: u64 = 63;
    let max_lba = 1024 * HEADS * SECTORS;
    if lba >= max_lba {
        target[0] = 0xFE;
        target[1] = 0xFF;
        target[2] = 0xFF;
        return;
    }
    let cylinder = lba / (HEADS * SECTORS);
    let head = (lba / SECTORS) % HEADS;
    let sector = (lba % SECTORS) + 1;
    target[0] = head as u8;
    target[1] = ((sector & 0x3F) | ((cylinder >> 2) & 0xC0)) as u8;
    target[2] = (cylinder & 0xFF) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Scheme;
    use crate::partition::read_partition_table;
    use std::io::Cursor;

    const SECTOR: u32 = 512;
    const TOTAL_LBAS: u64 = 2048; // 1 MiB

    fn write_mbr_entry(
        image: &mut [u8],
        offset: usize,
        status: u8,
        kind: u8,
        start: u32,
        sectors: u32,
    ) {
        image[offset] = status;
        image[offset + 4] = kind;
        image[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        image[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
    }

    fn build_mbr_image() -> Vec<u8> {
        let mut image = vec![0u8; (TOTAL_LBAS * SECTOR as u64) as usize];
        image[510] = 0x55;
        image[511] = 0xAA;
        image[440..444].copy_from_slice(&0x1234_5678u32.to_le_bytes());

        // Ranura 1: primaria de 100 sectores, arrancable.
        write_mbr_entry(&mut image, 446, 0x80, 0x07, 63, 100);
        // Ranura 2: contenedor extendido en LBA 200 con 800 sectores.
        write_mbr_entry(&mut image, 446 + 16, 0x00, 0x0F, 200, 800);

        // Primer EBR en LBA 200: lógica en 201..300 y siguiente EBR en 400.
        let ebr1 = 200usize * SECTOR as usize;
        image[ebr1 + 510] = 0x55;
        image[ebr1 + 511] = 0xAA;
        write_mbr_entry(&mut image, ebr1 + 446, 0x00, 0x07, 1, 100);
        write_mbr_entry(&mut image, ebr1 + 462, 0x00, 0x05, 200, 100);

        // Segundo EBR en LBA 400: lógica en 401..500, sin siguiente.
        let ebr2 = 400usize * SECTOR as usize;
        image[ebr2 + 510] = 0x55;
        image[ebr2 + 511] = 0xAA;
        write_mbr_entry(&mut image, ebr2 + 446, 0x00, 0x0B, 1, 100);

        image
    }

    #[test]
    fn detecta_protective_mbr() {
        let mut mbr = vec![0u8; 512];
        assert!(!has_protective_entry(&mbr));
        mbr[446 + 4] = 0xEE;
        assert!(has_protective_entry(&mbr));
    }

    #[test]
    fn lee_primarias_y_cadena_de_logicas() {
        let image = build_mbr_image();
        let mut cursor = Cursor::new(image.as_slice());
        let state = read_partition_table(&mut cursor, image.len() as u64, SECTOR).unwrap();
        let table = match state {
            crate::model::TableState::Present(table) => table,
            other => panic!("se esperaba una tabla presente, llegó {other:?}"),
        };

        assert_eq!(table.scheme, Scheme::Mbr);
        assert_eq!(table.disk_id.as_deref(), Some("0x12345678"));
        assert_eq!(table.partitions.len(), 4);

        let primary = &table.partitions[0];
        assert_eq!(primary.number, 1);
        assert_eq!(primary.type_name, "Primary");
        assert_eq!(primary.type_id, "0x07");
        assert_eq!(primary.offset_bytes, 63 * 512);
        assert_eq!(primary.size_bytes, 100 * 512);
        assert!(primary.bootable);

        let extended = &table.partitions[1];
        assert_eq!(extended.number, 2);
        assert_eq!(extended.type_name, "Extended");
        assert!(extended.container);

        let logical1 = &table.partitions[2];
        assert_eq!(logical1.number, 5);
        assert_eq!(logical1.type_name, "Logical");
        assert_eq!(logical1.offset_bytes, 201 * 512);
        assert!(logical1.logical);

        let logical2 = &table.partitions[3];
        assert_eq!(logical2.number, 6);
        assert_eq!(logical2.type_id, "0x0B");
        assert_eq!(logical2.offset_bytes, 401 * 512);

        // El contenedor extendido no se cuenta como espacio usado.
        let expected_free = (TOTAL_LBAS - 300) * 512;
        assert_eq!(table.free_bytes, expected_free);
    }

    #[test]
    fn detecta_ciclo_en_la_cadena_ebr() {
        let mut image = build_mbr_image();
        // El segundo EBR apunta a sí mismo (400 - 200 = 200).
        let ebr2 = 400usize * SECTOR as usize;
        write_mbr_entry(&mut image, ebr2 + 462, 0x00, 0x05, 200, 100);
        let mut cursor = Cursor::new(image.as_slice());
        let error = read_partition_table(&mut cursor, image.len() as u64, SECTOR).unwrap_err();
        assert!(matches!(error, Error::InvalidPartitionTable(msg) if msg.contains("loop")));
    }

    #[test]
    fn rechaza_ebr_con_firma_invalida() {
        let mut image = build_mbr_image();
        let ebr1 = 200usize * SECTOR as usize;
        image[ebr1 + 510] = 0x00;
        let mut cursor = Cursor::new(image.as_slice());
        let error = read_partition_table(&mut cursor, image.len() as u64, SECTOR).unwrap_err();
        assert!(
            matches!(error, Error::InvalidPartitionTable(msg) if msg.contains("EBR signature"))
        );
    }

    #[test]
    fn rechaza_particion_que_excede_el_disco() {
        let mut image = vec![0u8; (TOTAL_LBAS * SECTOR as u64) as usize];
        image[510] = 0x55;
        image[511] = 0xAA;
        write_mbr_entry(&mut image, 446, 0x00, 0x07, 2000, 100);
        let mut cursor = Cursor::new(image.as_slice());
        let error = read_partition_table(&mut cursor, image.len() as u64, SECTOR).unwrap_err();
        assert!(matches!(error, Error::InvalidPartitionTable(msg) if msg.contains("past the end")));
    }

    fn table_from_cursor(cursor: &mut Cursor<Vec<u8>>) -> PartitionTable {
        match read_partition_table(cursor, cursor.get_ref().len() as u64, SECTOR).unwrap() {
            crate::model::TableState::Present(table) => table,
            other => panic!("se esperaba una tabla presente, llegó {other:?}"),
        }
    }

    #[test]
    fn borra_logica_y_reconstruye_cadena() {
        let mut cursor = Cursor::new(build_mbr_image());
        let table = table_from_cursor(&mut cursor);
        delete_partition(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 5).unwrap();

        let table = table_from_cursor(&mut cursor);
        let logicals: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .collect();
        assert_eq!(logicals.len(), 1);
        assert_eq!(logicals[0].number, 5);
        assert_eq!(logicals[0].offset_bytes, 401 * 512);
        assert_eq!(logicals[0].type_id, "0x0B");

        // El primer EBR ahora describe la lógica que estaba en el segundo y
        // el antiguo segundo EBR queda limpio.
        let bytes = cursor.into_inner();
        let ebr1 = 200 * 512;
        assert_eq!(bytes[ebr1 + 510], 0x55);
        assert_eq!(bytes[ebr1 + 511], 0xAA);
        assert_eq!(bytes[ebr1 + 446 + 4], 0x0B);
        let relative =
            u32::from_le_bytes(bytes[ebr1 + 446 + 8..ebr1 + 446 + 12].try_into().unwrap());
        assert_eq!(relative, 201);
        assert_eq!(bytes[ebr1 + 462 + 4], 0);
        let ebr2 = 400 * 512;
        assert!(bytes[ebr2..ebr2 + 512].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn borrar_todas_las_logicas_deja_contenedor_vacio_legible() {
        let mut cursor = Cursor::new(build_mbr_image());
        let table = table_from_cursor(&mut cursor);
        delete_partition(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 5).unwrap();

        let table = table_from_cursor(&mut cursor);
        delete_partition(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 5).unwrap();

        let table = table_from_cursor(&mut cursor);
        assert_eq!(table.partitions.len(), 2);
        assert!(table.partitions.iter().all(|partition| !partition.logical));
        assert!(table.partitions.iter().any(|partition| partition.container));

        let bytes = cursor.into_inner();
        let ebr1 = 200 * 512;
        assert_eq!(bytes[ebr1 + 510], 0x55);
        assert_eq!(bytes[ebr1 + 511], 0xAA);
        assert_eq!(bytes[ebr1 + 446 + 4], 0);
        assert_eq!(bytes[ebr1 + 462 + 4], 0);
    }

    #[test]
    fn borra_contenedor_extendido_y_limpia_sus_ebrs() {
        let mut cursor = Cursor::new(build_mbr_image());
        let table = table_from_cursor(&mut cursor);
        delete_partition(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 2).unwrap();

        let table = table_from_cursor(&mut cursor);
        assert_eq!(table.partitions.len(), 1);
        assert_eq!(table.partitions[0].number, 1);
        assert_eq!(table.partitions[0].type_id, "0x07");

        let bytes = cursor.into_inner();
        for lba in [200usize, 400usize] {
            let start = lba * 512;
            assert!(bytes[start..start + 512].iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn crea_extendida_y_logicas_y_reconstruye_cadena_al_borrar() {
        let mib = 1024 * 1024u64;
        let total = 16 * mib;
        let mut cursor = Cursor::new(vec![0u8; total as usize]);
        format_mbr(&mut cursor, total, SECTOR).unwrap();

        let table = table_from_cursor(&mut cursor);
        create_primary(&mut cursor, total, SECTOR, &table, Some(mib)).unwrap();
        let table = table_from_cursor(&mut cursor);
        let extended = create_extended(&mut cursor, total, SECTOR, &table, Some(8 * mib)).unwrap();
        assert_eq!(extended.number, 2);
        assert_eq!(extended.type_name, "Extended");
        assert_eq!(extended.type_id, "0x0F");
        assert!(extended.container);
        assert_eq!(extended.offset_bytes, 2 * mib);
        assert_eq!(extended.size_bytes, 8 * mib);

        let table = table_from_cursor(&mut cursor);
        let first = create_logical(&mut cursor, total, SECTOR, &table, Some(2 * mib)).unwrap();
        assert_eq!(first.number, 5);
        assert_eq!(first.offset_bytes, 3 * mib);
        assert_eq!(first.size_bytes, 2 * mib);

        let table = table_from_cursor(&mut cursor);
        let second = create_logical(&mut cursor, total, SECTOR, &table, Some(mib)).unwrap();
        assert_eq!(second.number, 6);
        assert_eq!(second.offset_bytes, 6 * mib);
        assert_eq!(second.size_bytes, mib);

        let table = table_from_cursor(&mut cursor);
        let logicals: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .collect();
        assert_eq!(logicals.len(), 2);
        assert_eq!(logicals[0].number, 5);
        assert_eq!(logicals[0].offset_bytes, 3 * mib);
        assert_eq!(logicals[1].number, 6);
        assert_eq!(logicals[1].offset_bytes, 6 * mib);

        // Al borrar la primera lógica, la segunda ocupa el EBR inicial y se
        // renumera a 5 conservando su posición de datos.
        delete_partition(&mut cursor, total, SECTOR, &table, 5).unwrap();
        let table = table_from_cursor(&mut cursor);
        let logicals: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .collect();
        assert_eq!(logicals.len(), 1);
        assert_eq!(logicals[0].number, 5);
        assert_eq!(logicals[0].offset_bytes, 6 * mib);
        assert_eq!(logicals[0].size_bytes, mib);

        let slots = read_ebr_slots(
            &mut cursor,
            total / u64::from(SECTOR),
            SECTOR,
            2 * mib / 512,
        )
        .unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].ebr_lba, 2 * mib / 512);

        delete_partition(&mut cursor, total, SECTOR, &table, 5).unwrap();
        let table = table_from_cursor(&mut cursor);
        assert_eq!(table.partitions.len(), 2);
        assert!(table.partitions.iter().all(|partition| !partition.logical));
        assert!(table.partitions.iter().any(|partition| partition.container));

        // El contenedor vacío vuelve a aceptar lógicas.
        let table = table_from_cursor(&mut cursor);
        let third = create_logical(&mut cursor, total, SECTOR, &table, Some(mib)).unwrap();
        assert_eq!(third.number, 5);
        assert_eq!(third.offset_bytes, 3 * mib);
    }

    #[test]
    fn marca_y_desmarca_primaria_y_rechaza_logicas_o_extendida() {
        let mut cursor = Cursor::new(build_mbr_image());
        let table = table_from_cursor(&mut cursor);
        assert!(table.partitions[0].bootable);

        set_active(&mut cursor, SECTOR, &table, 1, false).unwrap();
        let table = table_from_cursor(&mut cursor);
        assert!(!table.partitions[0].bootable);

        set_active(&mut cursor, SECTOR, &table, 1, true).unwrap();
        let table = table_from_cursor(&mut cursor);
        assert!(table.partitions[0].bootable);

        for number in [2, 5] {
            let error = set_active(&mut cursor, SECTOR, &table, number, true).unwrap_err();
            assert!(matches!(error, Error::Message(msg) if msg.contains("primary")));
        }
    }

    #[test]
    fn cambia_tipo_de_primaria_contenedor_y_logica() {
        let mut cursor = Cursor::new(build_mbr_image());
        let table = table_from_cursor(&mut cursor);

        set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 1, 0x0C).unwrap();
        let table = table_from_cursor(&mut cursor);
        assert_eq!(table.partitions[0].type_id, "0x0C");
        assert!(table.partitions[0].bootable);
        assert_eq!(table.disk_id.as_deref(), Some("0x12345678"));

        set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 5, 0x83).unwrap();
        let table = table_from_cursor(&mut cursor);
        let logicals: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .collect();
        assert_eq!(logicals[0].type_id, "0x83");
        assert_eq!(logicals[0].offset_bytes, 201 * 512);
        assert_eq!(logicals[1].type_id, "0x0B");
        assert_eq!(logicals[1].offset_bytes, 401 * 512);

        set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 6, 0x07).unwrap();
        let table = table_from_cursor(&mut cursor);
        let logicals: Vec<_> = table
            .partitions
            .iter()
            .filter(|partition| partition.logical)
            .collect();
        assert_eq!(logicals[0].type_id, "0x83");
        assert_eq!(logicals[1].type_id, "0x07");

        // El contenedor solo acepta otro tipo extendido.
        set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 2, 0x05).unwrap();
        let table = table_from_cursor(&mut cursor);
        assert!(table.partitions[1].container);
        let error =
            set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, 2, 0x07).unwrap_err();
        assert!(matches!(error, Error::Message(msg) if msg.contains("extended")));

        for (number, kind) in [(1, 0x00), (1, 0xEE), (1, 0x0F), (5, 0x0F), (5, 0x00)] {
            let error =
                set_partition_type(&mut cursor, TOTAL_LBAS * 512, SECTOR, &table, number, kind)
                    .unwrap_err();
            assert!(
                matches!(error, Error::Message(msg) if msg.contains("valid") || msg.contains("extended") || msg.contains("reserved"))
            );
        }
    }
}
