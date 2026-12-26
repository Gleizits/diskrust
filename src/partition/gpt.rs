//! Lector y escritor de tablas GPT según la especificación UEFI (2.10).
//!
//! Validaciones principales:
//! - Firma `EFI PART` y revisión 1.0.
//! - CRC32 de la cabecera (con su propio campo CRC a cero).
//! - CRC32 del arreglo completo de entradas (128 × 128 B por defecto).
//! - Si la cabecera primaria (LBA 1) falla, se intenta la copia de respaldo
//!   ubicada en el último LBA del disco. Toda la aritmética de sectores usa
//!   `u64` y comprobaciones de desbordamiento para no confiar en el tamaño
//!   que declara la propia cabecera.

use std::io::{Read, Seek, Write};

use crc::{CRC_32_ISO_HDLC, Crc};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::model::{Partition, PartitionTable, Scheme};
use crate::partition::{read_at, read_lba, validate_sector_size, write_at};

const SIGNATURE: &[u8; 8] = b"EFI PART";
const REVISION_1_0: u32 = 0x0001_0000;
const MIN_HEADER_SIZE: u32 = 92;
const MIN_ENTRY_SIZE: u32 = 128;
/// Límite defensivo: 4096 entradas es más que suficiente para cualquier disco
/// real y evita que una cabecera maliciosa pida leer gigabytes.
const MAX_ENTRIES: u32 = 4096;
const MAX_TABLE_BYTES: u64 = 8 * 1024 * 1024;
/// Disposición estándar que escriben DiskRust y la mayoría de herramientas:
/// 128 entradas de 128 bytes. El lector acepta otras válidas, pero al
/// modificar una tabla se normaliza a esta disposición.
pub(crate) const STANDARD_ENTRY_COUNT: u32 = 128;
const STANDARD_ENTRY_SIZE: u32 = 128;
const STANDARD_TABLE_BYTES: usize = (STANDARD_ENTRY_COUNT * STANDARD_ENTRY_SIZE) as usize;

/// Geometría calculada para una tabla GPT estándar.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    total_lbas: u64,
    entry_sectors: u64,
    first_usable_lba: u64,
    last_usable_lba: u64,
    backup_entries_lba: u64,
}

/// Cabecera GPT ya validada (campos necesarios para leer las entradas).
struct Header {
    first_usable_lba: u64,
    last_usable_lba: u64,
    disk_guid: Uuid,
    entries_lba: u64,
    num_entries: u32,
    entry_size: u32,
    entries_crc32: u32,
}

/// Lee y valida la tabla GPT de un disco.
///
/// El resultado es `Err(Error::InvalidPartitionTable)` cuando tanto la copia
/// primaria como la de respaldo son inválidas; los detalles de ambos fallos
/// se incluyen en el mensaje.
pub fn read_gpt<R: Read + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
) -> Result<PartitionTable> {
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    // GPT necesita al menos: MBR protectivo (LBA 0), cabecera primaria (LBA 1),
    // 32 sectores de entradas y la cabecera de respaldo al final.
    if total_lbas < 34 {
        return Err(Error::InvalidPartitionTable(
            "disk is too small for a GPT layout".to_string(),
        ));
    }

    let mut notes = Vec::new();
    let (header, partitions) = match load_at(reader, 1, total_lbas, sector_size) {
        Ok(loaded) => loaded,
        Err(primary_error) => {
            let backup_lba = total_lbas - 1;
            match load_at(reader, backup_lba, total_lbas, sector_size) {
                Ok(loaded) => {
                    notes.push(format!(
                        "primary GPT is invalid ({primary_error}); using the backup GPT"
                    ));
                    loaded
                }
                Err(backup_error) => {
                    return Err(Error::InvalidPartitionTable(format!(
                        "primary GPT: {primary_error}; backup GPT: {backup_error}"
                    )));
                }
            }
        }
    };

    let usable_bytes = (header.last_usable_lba - header.first_usable_lba + 1) * sector;
    let used_bytes: u64 = partitions.iter().map(|p| p.size_bytes).sum();
    let free_bytes = usable_bytes.saturating_sub(used_bytes);

    Ok(PartitionTable {
        scheme: Scheme::Gpt,
        disk_id: Some(header.disk_guid.to_string()),
        free_bytes,
        partitions,
        notes,
    })
}

/// Calcula el rango de LBAs utilizables de una tabla GPT estándar.
///
/// Reserva el LBA 0 para el MBR protectivo, el LBA 1 para la cabecera
/// primaria, las entradas primarias a continuación, las entradas de respaldo
/// antes del último LBA y la cabecera de respaldo en el último LBA.
pub(crate) fn standard_usable_range(total_size: u64, sector_size: u32) -> Result<(u64, u64)> {
    let geometry = standard_geometry(total_size, sector_size)?;
    Ok((geometry.first_usable_lba, geometry.last_usable_lba))
}

fn standard_geometry(total_size: u64, sector_size: u32) -> Result<Geometry> {
    validate_sector_size(sector_size)?;
    let sector = u64::from(sector_size);
    let total_lbas = total_size / sector;
    let entry_sectors = (STANDARD_TABLE_BYTES as u64).div_ceil(sector);
    // Hacen falta MBR + cabecera primaria + entradas primarias + al menos un
    // sector utilizable + entradas de respaldo + cabecera de respaldo.
    let minimum_lbas = entry_sectors
        .checked_mul(2)
        .and_then(|value| value.checked_add(4))
        .ok_or_else(|| Error::Message("GPT geometry overflows".to_string()))?;
    if total_lbas < minimum_lbas {
        return Err(Error::Message(
            "disk is too small for a GPT layout".to_string(),
        ));
    }

    let first_usable_lba = 2 + entry_sectors;
    let backup_header_lba = total_lbas - 1;
    let backup_entries_lba = backup_header_lba - entry_sectors;
    let last_usable_lba = backup_entries_lba - 1;

    Ok(Geometry {
        total_lbas,
        entry_sectors,
        first_usable_lba,
        last_usable_lba,
        backup_entries_lba,
    })
}

/// Escribe una tabla GPT completa y válida con la disposición estándar.
///
/// Se regeneran el MBR protectivo, ambas cabeceras (con sus CRC32) y ambas
/// copias del arreglo de entradas. Las particiones recibidas deben caber en
/// el rango utilizable y no solaparse; sus números indican la ranura GPT.
pub(crate) fn write_gpt<R: Read + Write + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
    disk_guid: Uuid,
    partitions: &[Partition],
) -> Result<()> {
    let geometry = standard_geometry(total_size, sector_size)?;
    let entries = encode_entries(partitions, geometry, sector_size)?;
    let entries_crc = crc32(&entries[..STANDARD_TABLE_BYTES]);

    let sector = u64::from(sector_size);
    let sector_len = sector_size as usize;
    let backup_header_lba = geometry.total_lbas - 1;

    let primary_header = build_header(
        1,
        backup_header_lba,
        geometry,
        disk_guid,
        2,
        entries_crc,
        sector_len,
    );
    let backup_header = build_header(
        backup_header_lba,
        1,
        geometry,
        disk_guid,
        geometry.backup_entries_lba,
        entries_crc,
        sector_len,
    );
    let protective_mbr = build_protective_mbr(geometry.total_lbas, sector_len);

    // Primero los datos y luego las cabeceras: si algo falla a mitad, el CRC
    // de la cabecera primaria no validará una tabla a medio escribir.
    write_at(reader, 0, &protective_mbr)?;
    write_at(reader, 2 * sector, &entries)?;
    write_at(reader, geometry.backup_entries_lba * sector, &entries)?;
    write_at(reader, sector, &primary_header)?;
    write_at(reader, backup_header_lba * sector, &backup_header)?;
    Ok(())
}

fn encode_entries(
    partitions: &[Partition],
    geometry: Geometry,
    sector_size: u32,
) -> Result<Vec<u8>> {
    let sector = u64::from(sector_size);
    let bytes = geometry
        .entry_sectors
        .checked_mul(sector)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| Error::Message("GPT entry array is too large".to_string()))?;
    let mut entries = vec![0u8; bytes];
    let mut seen = [false; STANDARD_ENTRY_COUNT as usize];
    let mut ranges: Vec<(u64, u64, u32)> = Vec::with_capacity(partitions.len());

    for partition in partitions {
        let slot = partition
            .number
            .checked_sub(1)
            .filter(|index| *index < STANDARD_ENTRY_COUNT)
            .ok_or_else(|| {
                Error::Message(format!(
                    "GPT partition number {} is outside the standard 1..{STANDARD_ENTRY_COUNT} range",
                    partition.number
                ))
            })?;
        if seen[slot as usize] {
            return Err(Error::Message(format!(
                "duplicate GPT partition number {}",
                partition.number
            )));
        }
        seen[slot as usize] = true;

        if partition.size_bytes == 0
            || partition.offset_bytes % sector != 0
            || partition.size_bytes % sector != 0
        {
            return Err(Error::Message(format!(
                "GPT partition {} is not aligned to the sector size",
                partition.number
            )));
        }
        let first_lba = partition.offset_bytes / sector;
        let sectors = partition.size_bytes / sector;
        let last_lba = first_lba
            .checked_add(sectors - 1)
            .ok_or_else(|| Error::Message("GPT partition range overflows".to_string()))?;
        if first_lba < geometry.first_usable_lba || last_lba > geometry.last_usable_lba {
            return Err(Error::Message(format!(
                "GPT partition {} lies outside the usable range {}..{}",
                partition.number, geometry.first_usable_lba, geometry.last_usable_lba
            )));
        }
        ranges.push((first_lba, last_lba, partition.number));

        let type_guid = Uuid::parse_str(&partition.type_id).map_err(|_| {
            Error::Message(format!(
                "invalid GPT type GUID '{}' on partition {}",
                partition.type_id, partition.number
            ))
        })?;
        let unique_guid = match partition.unique_id.as_deref() {
            Some(text) => Uuid::parse_str(text).map_err(|_| {
                Error::Message(format!(
                    "invalid GPT unique GUID '{text}' on partition {}",
                    partition.number
                ))
            })?,
            None => Uuid::new_v4(),
        };

        let offset = slot as usize * STANDARD_ENTRY_SIZE as usize;
        let entry = &mut entries[offset..offset + STANDARD_ENTRY_SIZE as usize];
        write_guid(type_guid, &mut entry[0..16]);
        write_guid(unique_guid, &mut entry[16..32]);
        entry[32..40].copy_from_slice(&first_lba.to_le_bytes());
        entry[40..48].copy_from_slice(&last_lba.to_le_bytes());

        let mut attributes = partition.attributes.unwrap_or(0);
        if partition.bootable {
            attributes |= 1 << 2;
        } else {
            attributes &= !(1 << 2);
        }
        entry[48..56].copy_from_slice(&attributes.to_le_bytes());

        let name = partition.name.as_deref().unwrap_or("");
        for (index, unit) in name.encode_utf16().take(36).enumerate() {
            entry[56 + index * 2..58 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    ranges.sort_by_key(|range| range.0);
    for pair in ranges.windows(2) {
        if pair[0].1 >= pair[1].0 {
            return Err(Error::Message(format!(
                "GPT partitions {} and {} overlap",
                pair[0].2, pair[1].2
            )));
        }
    }

    Ok(entries)
}

fn build_header(
    current_lba: u64,
    alternate_lba: u64,
    geometry: Geometry,
    disk_guid: Uuid,
    entries_lba: u64,
    entries_crc: u32,
    sector_len: usize,
) -> Vec<u8> {
    let mut header = vec![0u8; sector_len];
    header[0..8].copy_from_slice(SIGNATURE);
    header[8..12].copy_from_slice(&REVISION_1_0.to_le_bytes());
    header[12..16].copy_from_slice(&MIN_HEADER_SIZE.to_le_bytes());
    // El campo CRC (16..20) y los reservados (20..24) quedan en cero.
    header[24..32].copy_from_slice(&current_lba.to_le_bytes());
    header[32..40].copy_from_slice(&alternate_lba.to_le_bytes());
    header[40..48].copy_from_slice(&geometry.first_usable_lba.to_le_bytes());
    header[48..56].copy_from_slice(&geometry.last_usable_lba.to_le_bytes());
    write_guid(disk_guid, &mut header[56..72]);
    header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    header[80..84].copy_from_slice(&STANDARD_ENTRY_COUNT.to_le_bytes());
    header[84..88].copy_from_slice(&STANDARD_ENTRY_SIZE.to_le_bytes());
    header[88..92].copy_from_slice(&entries_crc.to_le_bytes());

    let header_crc = crc32(&header[..MIN_HEADER_SIZE as usize]);
    header[16..20].copy_from_slice(&header_crc.to_le_bytes());
    header
}

fn build_protective_mbr(total_lbas: u64, sector_len: usize) -> Vec<u8> {
    let mut sector = vec![0u8; sector_len];
    sector[510] = 0x55;
    sector[511] = 0xAA;

    let entry = &mut sector[446..462];
    entry[0] = 0x00;
    entry[1] = 0x00;
    entry[2] = 0x02;
    entry[3] = 0x00;
    entry[4] = 0xEE;
    entry[5] = 0xFF;
    entry[6] = 0xFF;
    entry[7] = 0xFF;
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    let sectors = total_lbas.saturating_sub(1).min(u64::from(u32::MAX)) as u32;
    entry[12..16].copy_from_slice(&sectors.to_le_bytes());
    sector
}

/// Escribe un GUID en el formato mixto de GPT (campos iniciales little-endian).
fn write_guid(guid: Uuid, target: &mut [u8]) {
    let (d1, d2, d3, d4) = guid.as_fields();
    target[0..4].copy_from_slice(&d1.to_le_bytes());
    target[4..6].copy_from_slice(&d2.to_le_bytes());
    target[6..8].copy_from_slice(&d3.to_le_bytes());
    target[8..16].copy_from_slice(d4);
}

/// Lee una cabecera en `lba` y, si es válida, carga y valida sus entradas.
/// Los errores son cadenas simples para poder combinarlos en el mensaje final.
fn load_at<R: Read + Seek>(
    reader: &mut R,
    lba: u64,
    total_lbas: u64,
    sector_size: u32,
) -> std::result::Result<(Header, Vec<Partition>), String> {
    let sector_bytes =
        read_lba(reader, lba, sector_size).map_err(|e| format!("cannot read LBA {lba}: {e}"))?;
    let header = parse_header(&sector_bytes, lba, total_lbas, sector_size)?;
    let partitions = load_entries(reader, &header, sector_size)?;
    Ok((header, partitions))
}

/// Valida la cabecera de un sector y extrae sus campos.
fn parse_header(
    sector_bytes: &[u8],
    located_lba: u64,
    total_lbas: u64,
    sector_size: u32,
) -> std::result::Result<Header, String> {
    if sector_bytes.len() < MIN_HEADER_SIZE as usize {
        return Err("sector is too small for a GPT header".to_string());
    }
    if &sector_bytes[0..8] != SIGNATURE {
        return Err(format!("missing GPT signature at LBA {located_lba}"));
    }

    let revision = u32_le(sector_bytes, 8);
    if revision != REVISION_1_0 {
        return Err(format!("unsupported GPT revision 0x{revision:08X}"));
    }

    let header_size = u32_le(sector_bytes, 12);
    if header_size < MIN_HEADER_SIZE || header_size > sector_size {
        return Err(format!("invalid GPT header size {header_size}"));
    }

    let stored_crc = u32_le(sector_bytes, 16);
    let mut crc_input = sector_bytes[..header_size as usize].to_vec();
    // El campo CRC de la cabecera se calcula con sus propios 4 bytes en cero.
    crc_input[16..20].fill(0);
    let computed_crc = crc32(&crc_input);
    if computed_crc != stored_crc {
        return Err(format!(
            "GPT header CRC mismatch (stored 0x{stored_crc:08X}, computed 0x{computed_crc:08X})"
        ));
    }

    let current_lba = u64_le(sector_bytes, 24);
    if current_lba != located_lba {
        return Err(format!(
            "GPT header says it lives at LBA {current_lba}, but was read at LBA {located_lba}"
        ));
    }

    let alternate_lba = u64_le(sector_bytes, 32);
    if alternate_lba == current_lba || alternate_lba >= total_lbas {
        return Err(format!("invalid alternate GPT LBA {alternate_lba}"));
    }

    let first_usable_lba = u64_le(sector_bytes, 40);
    let last_usable_lba = u64_le(sector_bytes, 48);
    if first_usable_lba < 2 || first_usable_lba > last_usable_lba || last_usable_lba >= total_lbas {
        return Err(format!(
            "invalid usable LBA range {first_usable_lba}..{last_usable_lba}"
        ));
    }

    let disk_guid = guid_from_gpt_bytes(&sector_bytes[56..72]);
    let entries_lba = u64_le(sector_bytes, 72);
    let num_entries = u32_le(sector_bytes, 80);
    let entry_size = u32_le(sector_bytes, 84);
    let entries_crc32 = u32_le(sector_bytes, 88);

    if num_entries == 0 || num_entries > MAX_ENTRIES {
        return Err(format!("invalid GPT entry count {num_entries}"));
    }
    if entry_size < MIN_ENTRY_SIZE || entry_size % 8 != 0 {
        return Err(format!("invalid GPT entry size {entry_size}"));
    }

    let table_bytes = u64::from(num_entries)
        .checked_mul(u64::from(entry_size))
        .filter(|bytes| *bytes <= MAX_TABLE_BYTES)
        .ok_or_else(|| format!("GPT entry array is too large ({num_entries} × {entry_size})"))?;

    // La tabla de entradas debe caber completa dentro del disco.
    let entries_offset = entries_lba
        .checked_mul(u64::from(sector_size))
        .ok_or_else(|| "GPT entry array offset overflows".to_string())?;
    let entries_end = entries_offset
        .checked_add(table_bytes)
        .ok_or_else(|| "GPT entry array end overflows".to_string())?;
    if entries_end > total_lbas * u64::from(sector_size) {
        return Err("GPT entry array extends past the end of the disk".to_string());
    }

    Ok(Header {
        first_usable_lba,
        last_usable_lba,
        disk_guid,
        entries_lba,
        num_entries,
        entry_size,
        entries_crc32,
    })
}

/// Carga el arreglo de entradas, verifica su CRC y construye las particiones.
fn load_entries<R: Read + Seek>(
    reader: &mut R,
    header: &Header,
    sector_size: u32,
) -> std::result::Result<Vec<Partition>, String> {
    let entry_size = header.entry_size as usize;
    let table_bytes = header.num_entries as usize * entry_size;
    let offset = header.entries_lba * u64::from(sector_size);

    let mut raw = vec![0u8; table_bytes];
    read_at(reader, offset, &mut raw)
        .map_err(|e| format!("cannot read the GPT entry array: {e}"))?;

    let computed_crc = crc32(&raw);
    if computed_crc != header.entries_crc32 {
        return Err(format!(
            "GPT entry array CRC mismatch (stored 0x{:08X}, computed 0x{computed_crc:08X})",
            header.entries_crc32
        ));
    }

    let mut partitions = Vec::new();
    for index in 0..header.num_entries as usize {
        let entry = &raw[index * entry_size..(index + 1) * entry_size];
        // Una entrada con el GUID de tipo todo a ceros está sin usar.
        if entry[0..16].iter().all(|byte| *byte == 0) {
            continue;
        }

        let type_guid = guid_from_gpt_bytes(&entry[0..16]);
        let unique_guid = guid_from_gpt_bytes(&entry[16..32]);
        let first_lba = u64_le(entry, 32);
        let last_lba = u64_le(entry, 40);
        let attributes = u64_le(entry, 48);

        if last_lba < first_lba
            || first_lba < header.first_usable_lba
            || last_lba > header.last_usable_lba
        {
            return Err(format!(
                "GPT partition {} has an invalid LBA range {first_lba}..{last_lba}",
                index + 1
            ));
        }

        let sectors = last_lba - first_lba + 1;
        let type_key = type_guid.to_string();
        partitions.push(Partition {
            number: (index + 1) as u32,
            type_name: gpt_type_name(&type_key).to_string(),
            type_id: type_key,
            size_bytes: sectors * u64::from(sector_size),
            offset_bytes: first_lba * u64::from(sector_size),
            // Bit 2 de los atributos GPT: partición arrancable en BIOS legado.
            bootable: attributes & (1 << 2) != 0,
            name: decode_utf16_name(&entry[56..128]),
            unique_id: Some(unique_guid.to_string()),
            attributes: Some(attributes),
            logical: false,
            container: false,
        });
    }

    Ok(partitions)
}

/// Convierte un GUID almacenado en formato GPT (campos little-endian) a `Uuid`.
fn guid_from_gpt_bytes(raw: &[u8]) -> Uuid {
    let d1 = u32::from_le_bytes(raw[0..4].try_into().expect("GUID slice has 16 bytes"));
    let d2 = u16::from_le_bytes(raw[4..6].try_into().expect("GUID slice has 16 bytes"));
    let d3 = u16::from_le_bytes(raw[6..8].try_into().expect("GUID slice has 16 bytes"));
    let d4: [u8; 8] = raw[8..16].try_into().expect("GUID slice has 16 bytes");
    Uuid::from_fields(d1, d2, d3, &d4)
}

/// Decodifica el nombre UTF-16LE de 72 bytes; corta en el primer NUL.
fn decode_utf16_name(bytes: &[u8]) -> Option<String> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect();
    if units.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&units))
    }
}

/// Nombres legibles para los GUID de tipo más comunes. La clave es el GUID en
/// minúsculas con guiones (formato de `Uuid::to_string`).
pub(crate) fn gpt_type_name(guid: &str) -> &'static str {
    match guid {
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" => "EFI System",
        "21686148-6449-6e6f-744e-656564454649" => "BIOS Boot",
        "e3c9e316-0b5c-4db8-817d-f92df00215ae" => "Microsoft Reserved",
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" => "Microsoft Basic Data",
        "de94bba4-06d1-4d40-a16a-bfd50179d6ac" => "Microsoft Recovery",
        "0fc63daf-8483-4772-8e79-3d69d8477de4" => "Linux Filesystem",
        "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f" => "Linux Swap",
        "e6d6d379-f507-44c2-a23c-238f2a3df928" => "Linux LVM",
        "a19d880f-05fc-4d3b-a006-743f0f84911e" => "Linux RAID",
        "4f68bce3-e8cd-4db1-96e7-fbcaf984b709" => "Linux Root (x86-64)",
        "48465300-0000-11aa-aa11-00306543ecac" => "Apple HFS+",
        "7c3457ef-0000-11aa-aa11-00306543ecac" => "Apple APFS",
        _ => "Unknown",
    }
}

fn crc32(data: &[u8]) -> u32 {
    Crc::<u32>::new(&CRC_32_ISO_HDLC).checksum(data)
}

fn u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().expect("u32 slice"))
}

fn u64_le(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().expect("u64 slice"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use uuid::uuid;

    const SECTOR: u32 = 512;
    const TOTAL_LBAS: u64 = 2048; // imagen de 1 MiB
    const FIRST_USABLE: u64 = 34;
    const LAST_USABLE: u64 = TOTAL_LBAS - 34;

    const TYPE_LINUX: Uuid = uuid!("0fc63daf-8483-4772-8e79-3d69d8477de4");
    const TYPE_EFI: Uuid = uuid!("c12a7328-f81f-11d2-ba4b-00a0c93ec93b");

    /// Escribe un GUID en el formato mixto que usa GPT (primeros campos LE).
    fn write_guid(target: &mut [u8], guid: Uuid) {
        let (d1, d2, d3, d4) = guid.as_fields();
        target[0..4].copy_from_slice(&d1.to_le_bytes());
        target[4..6].copy_from_slice(&d2.to_le_bytes());
        target[6..8].copy_from_slice(&d3.to_le_bytes());
        target[8..16].copy_from_slice(d4);
    }

    // Ayudante de pruebas: los parámetros siguen el orden de los campos GPT.
    #[allow(clippy::too_many_arguments)]
    fn write_entry(
        image: &mut [u8],
        base_lba: u64,
        index: usize,
        type_guid: Uuid,
        unique_guid: Uuid,
        first_lba: u64,
        last_lba: u64,
        name: &str,
    ) {
        let offset = (base_lba as usize * SECTOR as usize) + index * 128;
        let entry = &mut image[offset..offset + 128];
        write_guid(&mut entry[0..16], type_guid);
        write_guid(&mut entry[16..32], unique_guid);
        entry[32..40].copy_from_slice(&first_lba.to_le_bytes());
        entry[40..48].copy_from_slice(&last_lba.to_le_bytes());
        // Atributo bit 2 para probar la bandera de arranque.
        entry[48..56].copy_from_slice(&4u64.to_le_bytes());
        for (slot, unit) in name.encode_utf16().take(36).enumerate() {
            entry[56 + slot * 2..58 + slot * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    fn build_gpt_image() -> Vec<u8> {
        let mut image = vec![0u8; (TOTAL_LBAS * SECTOR as u64) as usize];

        // MBR protectivo: firma 55 AA y entrada única de tipo 0xEE.
        image[510] = 0x55;
        image[511] = 0xAA;
        image[446 + 4] = 0xEE;
        image[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        image[446 + 12..446 + 16].copy_from_slice(&((TOTAL_LBAS - 1) as u32).to_le_bytes());

        // Entradas: 128 × 128 B en LBA 2; la copia de respaldo va en LBA 2015.
        let backup_entries_lba = TOTAL_LBAS - 33;
        let first = uuid!("11111111-2222-3333-4444-555555555555");
        let second = uuid!("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        write_entry(
            &mut image,
            2,
            0,
            TYPE_EFI,
            first,
            64,
            575,
            "EFI System Partition",
        );
        write_entry(
            &mut image,
            2,
            1,
            TYPE_LINUX,
            second,
            576,
            1500,
            "Linux data",
        );
        write_entry(
            &mut image,
            backup_entries_lba,
            0,
            TYPE_EFI,
            first,
            64,
            575,
            "EFI System Partition",
        );
        write_entry(
            &mut image,
            backup_entries_lba,
            1,
            TYPE_LINUX,
            second,
            576,
            1500,
            "Linux data",
        );

        let entries_crc = crc32(&image[2 * 512..2 * 512 + 128 * 128]);

        // Cabecera primaria en LBA 1 y respaldo en el último LBA.
        let disk_guid = uuid!("00112233-4455-6677-8899-aabbccddeeff");
        write_header(&mut image, 1, TOTAL_LBAS - 1, disk_guid, 2, entries_crc);
        write_header(
            &mut image,
            TOTAL_LBAS - 1,
            1,
            disk_guid,
            backup_entries_lba,
            entries_crc,
        );

        image
    }

    fn write_header(
        image: &mut [u8],
        current_lba: u64,
        alternate_lba: u64,
        disk_guid: Uuid,
        entries_lba: u64,
        entries_crc: u32,
    ) {
        let offset = current_lba as usize * SECTOR as usize;
        let header = &mut image[offset..offset + 92];
        header[0..8].copy_from_slice(SIGNATURE);
        header[8..12].copy_from_slice(&REVISION_1_0.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&current_lba.to_le_bytes());
        header[32..40].copy_from_slice(&alternate_lba.to_le_bytes());
        header[40..48].copy_from_slice(&FIRST_USABLE.to_le_bytes());
        header[48..56].copy_from_slice(&LAST_USABLE.to_le_bytes());
        write_guid(&mut header[56..72], disk_guid);
        header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&header[..92]);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn lee_gpt_valido_con_dos_particiones() {
        let image = build_gpt_image();
        let mut cursor = Cursor::new(image.as_slice());
        let table = read_gpt(&mut cursor, image.len() as u64, SECTOR).unwrap();

        assert_eq!(table.scheme, Scheme::Gpt);
        assert_eq!(
            table.disk_id.as_deref(),
            Some("00112233-4455-6677-8899-aabbccddeeff")
        );
        assert!(table.notes.is_empty());
        assert_eq!(table.partitions.len(), 2);

        let first = &table.partitions[0];
        assert_eq!(first.number, 1);
        assert_eq!(first.type_name, "EFI System");
        assert_eq!(first.type_id, TYPE_EFI.to_string());
        assert_eq!(first.offset_bytes, 64 * 512);
        assert_eq!(first.size_bytes, (575 - 64 + 1) * 512);
        assert_eq!(first.name.as_deref(), Some("EFI System Partition"));
        assert!(first.bootable);

        let second = &table.partitions[1];
        assert_eq!(second.type_name, "Linux Filesystem");
        assert_eq!(second.name.as_deref(), Some("Linux data"));
        assert_eq!(
            second.unique_id.as_deref(),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );

        let usable = (LAST_USABLE - FIRST_USABLE + 1) * 512;
        let used = first.size_bytes + second.size_bytes;
        assert_eq!(table.free_bytes, usable - used);
    }

    #[test]
    fn usa_el_respaldo_si_la_cabecera_primaria_esta_corrupta() {
        let mut image = build_gpt_image();
        // Dañar el CRC de la cabecera primaria para forzar el respaldo.
        image[512 + 16] ^= 0xFF;
        let mut cursor = Cursor::new(image.as_slice());
        let table = read_gpt(&mut cursor, image.len() as u64, SECTOR).unwrap();

        assert_eq!(table.partitions.len(), 2);
        assert_eq!(table.notes.len(), 1);
        assert!(table.notes[0].contains("backup GPT"));
    }

    #[test]
    fn usa_las_entradas_de_respaldo_si_las_primarias_estan_danadas() {
        let mut image = build_gpt_image();
        // El CRC de la cabecera primaria sigue siendo válido, pero el arreglo
        // de entradas primario ya no coincide con el CRC almacenado.
        image[2 * 512] ^= 0xFF;
        let mut cursor = Cursor::new(image.as_slice());
        let table = read_gpt(&mut cursor, image.len() as u64, SECTOR).unwrap();

        assert_eq!(table.partitions.len(), 2);
        assert!(table.notes[0].contains("entry array CRC mismatch"));
    }

    #[test]
    fn falla_si_primario_y_respaldo_son_invalidos() {
        let mut image = build_gpt_image();
        image[512 + 16] ^= 0xFF;
        let last = (TOTAL_LBAS as usize - 1) * 512;
        image[last + 16] ^= 0xFF;
        let mut cursor = Cursor::new(image.as_slice());
        let error = read_gpt(&mut cursor, image.len() as u64, SECTOR).unwrap_err();
        match error {
            Error::InvalidPartitionTable(message) => {
                assert!(message.contains("primary GPT"));
                assert!(message.contains("backup GPT"));
            }
            other => panic!("error inesperado: {other:?}"),
        }
    }

    #[test]
    fn gpt_sin_entradas_reporta_todo_el_espacio_libre() {
        let mut image = vec![0u8; (TOTAL_LBAS * SECTOR as u64) as usize];
        image[510] = 0x55;
        image[511] = 0xAA;
        image[446 + 4] = 0xEE;
        let entries_crc = crc32(&image[2 * 512..2 * 512 + 128 * 128]);
        write_header(&mut image, 1, TOTAL_LBAS - 1, Uuid::nil(), 2, entries_crc);
        write_header(
            &mut image,
            TOTAL_LBAS - 1,
            1,
            Uuid::nil(),
            TOTAL_LBAS - 33,
            entries_crc,
        );
        let mut cursor = Cursor::new(image.as_slice());
        let table = read_gpt(&mut cursor, image.len() as u64, SECTOR).unwrap();
        assert!(table.partitions.is_empty());
        assert_eq!(table.free_bytes, (LAST_USABLE - FIRST_USABLE + 1) * 512);
    }

    #[test]
    fn guid_gpt_se_convierte_con_endianness_mixto() {
        let raw = [
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ];
        assert_eq!(
            guid_from_gpt_bytes(&raw).to_string(),
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
        );
    }

    #[test]
    fn nombre_utf16_se_corta_en_el_primer_nulo() {
        let mut bytes = [0u8; 72];
        for (index, unit) in "Hola".encode_utf16().enumerate() {
            bytes[index * 2..index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_utf16_name(&bytes).as_deref(), Some("Hola"));
        assert_eq!(decode_utf16_name(&[0u8; 72]), None);
    }

    #[test]
    fn rechaza_disco_demasiado_pequeno() {
        let image = vec![0u8; 4096];
        let mut cursor = Cursor::new(image.as_slice());
        assert!(matches!(
            read_gpt(&mut cursor, 4096, SECTOR),
            Err(Error::InvalidPartitionTable(_))
        ));
    }
}
