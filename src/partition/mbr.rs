//! Lector de tablas MBR (DOS) con soporte para particiones lógicas (EBR).
//!
//! Convenciones:
//! - Las particiones primarias y el contenedor extendido se numeran 1..4
//!   según su ranura en la tabla.
//! - Las particiones lógicas se numeran desde 5, como los dispositivos
//!   `/dev/sda5`, `/dev/sda6`, etc.
//! - El contenedor extendido se marca con `container = true` y no se suma al
//!   espacio usado para no contar dos veces los sectores de sus lógicas.

use std::collections::HashSet;
use std::io::{Read, Seek};

use crate::error::{Error, Result};
use crate::model::{Partition, PartitionTable, Scheme};
use crate::partition::{MBR_BYTES, read_lba};

const MAX_LOGICAL_PARTITIONS: usize = 128;
const EXTENDED_TYPES: [u8; 3] = [0x05, 0x0F, 0x85];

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

/// Recorre la cadena de EBR desde el inicio del contenedor extendido.
///
/// Cada EBR tiene dos entradas: la primera describe una partición lógica
/// (desplazamiento relativo al propio EBR) y la segunda apunta al siguiente
/// EBR (desplazamiento relativo al inicio de la partición extendida).
fn read_logical_partitions<R: Read + Seek>(
    reader: &mut R,
    total_lbas: u64,
    sector_size: u32,
    extended_lba: u64,
    partitions: &mut Vec<Partition>,
) -> Result<()> {
    let sector = u64::from(sector_size);
    let mut visited = HashSet::new();
    let mut current_ebr = extended_lba;
    let mut next_number: u32 = 5;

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

            partitions.push(Partition {
                number: next_number,
                type_name: "Logical".to_string(),
                type_id: format!("0x{kind:02X}"),
                size_bytes: sectors * sector,
                offset_bytes: absolute_start * sector,
                bootable: logical_entry[0] == 0x80,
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

    Ok(())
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
}
