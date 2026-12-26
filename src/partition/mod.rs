//! Detección y lectura de tablas de particiones.
//!
//! El punto de entrada es [`read_partition_table`]: lee el primer sector, mira
//! si hay MBR protectivo (GPT) o un MBR clásico y delega en el módulo
//! correspondiente. Los parsers trabajan sobre cualquier `Read + Seek` para
//! poder probarlos con imágenes en memoria además de con archivos reales.

pub mod gpt;
pub mod mbr;

use std::io::{Read, Seek, SeekFrom, Write};

use crate::error::{Error, Result};
use crate::model::TableState;

/// Tamaño en bytes del sector de arranque MBR (siempre 512, aun con sectores
/// lógicos de 4096 bytes).
pub const MBR_BYTES: usize = 512;

/// Lee la tabla de particiones de un disco.
///
/// - `Ok(TableState::Absent)`: no hay firma MBR/GPT reconocible.
/// - `Ok(TableState::Present(..))`: tabla válida.
/// - `Err(Error::InvalidPartitionTable(..))`: la firma existe pero la tabla
///   está dañada (por ejemplo, CRC incorrecto en GPT primario y respaldo).
pub fn read_partition_table<R: Read + Seek>(
    reader: &mut R,
    total_size: u64,
    sector_size: u32,
) -> Result<TableState> {
    validate_sector_size(sector_size)?;

    let sector = u64::from(sector_size);
    if total_size < sector {
        return Ok(TableState::Absent);
    }

    let first_sector = read_lba(reader, 0, sector_size)?;
    let boot_signature_ok = first_sector[510] == 0x55 && first_sector[511] == 0xAA;
    if !boot_signature_ok {
        return Ok(TableState::Absent);
    }

    // Un MBR con una entrada de tipo 0xEE es el "protective MBR" que exige GPT.
    let table = if mbr::has_protective_entry(&first_sector[..MBR_BYTES]) {
        gpt::read_gpt(reader, total_size, sector_size)?
    } else {
        mbr::read_mbr(reader, total_size, sector_size, &first_sector)?
    };

    Ok(TableState::Present(table))
}

/// Lee un sector lógico completo comenzando en `lba`.
pub(crate) fn read_lba<R: Read + Seek>(
    reader: &mut R,
    lba: u64,
    sector_size: u32,
) -> Result<Vec<u8>> {
    let offset = lba
        .checked_mul(u64::from(sector_size))
        .ok_or_else(|| Error::InvalidPartitionTable(format!("LBA {lba} overflows the offset")))?;
    let mut buffer = vec![0u8; sector_size as usize];
    read_at(reader, offset, &mut buffer)?;
    Ok(buffer)
}

/// Lee exactamente `buffer.len()` bytes en `offset`, sin mover la posición
/// lógica del llamador más allá de este método.
pub(crate) fn read_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    buffer: &mut [u8],
) -> std::io::Result<()> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(buffer)
}

/// Escribe exactamente `data` en `offset` sin depender de la posición previa.
pub(crate) fn write_at<R: Write + Seek>(
    writer: &mut R,
    offset: u64,
    data: &[u8],
) -> std::io::Result<()> {
    writer.seek(SeekFrom::Start(offset))?;
    writer.write_all(data)
}

/// Pone a cero `length` bytes a partir de `offset`, en bloques acotados para
/// no reservar memoria proporcional al tamaño del disco.
pub(crate) fn zero_range<R: Write + Seek>(writer: &mut R, offset: u64, length: u64) -> Result<()> {
    const CHUNK: usize = 64 * 1024;
    if length == 0 {
        return Ok(());
    }
    writer.seek(SeekFrom::Start(offset))?;
    let zeros = vec![0u8; CHUNK];
    let mut remaining = length;
    while remaining > 0 {
        let chunk = remaining.min(CHUNK as u64) as usize;
        writer.write_all(&zeros[..chunk])?;
        remaining -= chunk as u64;
    }
    Ok(())
}

/// Comprueba que el tamaño de sector lógico sea potencia de dos y al menos
/// 512 bytes, que es lo mínimo que exige un MBR.
pub(crate) fn validate_sector_size(sector_size: u32) -> Result<()> {
    if (sector_size as usize) < MBR_BYTES || !sector_size.is_power_of_two() {
        return Err(Error::Message(format!(
            "unsupported sector size: {sector_size} bytes"
        )));
    }
    Ok(())
}

/// Busca el primer hueco libre alineado dentro de `[region_start, region_end)`.
///
/// `reservations` son rangos `[inicio, fin)` en LBAs ya ocupados. Si
/// `size_bytes` es `None` se toma todo el hueco alineado disponible. Devuelve
/// `(start_lba, sectores)` o `None` si no hay espacio suficiente.
pub(crate) fn find_free_gap(
    reservations: &[(u64, u64)],
    region_start: u64,
    region_end: u64,
    align_lba: u64,
    sector_size: u32,
    size_bytes: Option<u64>,
) -> Result<Option<(u64, u64)>> {
    let sector = u64::from(sector_size);
    let requested_sectors = size_bytes.map(|bytes| bytes.div_ceil(sector).max(1));

    let mut ranges: Vec<(u64, u64)> = reservations
        .iter()
        .filter_map(|(start, end)| {
            let start = (*start).max(region_start);
            let end = (*end).min(region_end);
            (start < end).then_some((start, end))
        })
        .collect();
    ranges.sort_unstable();

    let mut cursor = region_start;
    for (start, end) in ranges {
        if cursor < start
            && let Some(found) = try_gap(cursor, start, align_lba, requested_sectors)?
        {
            return Ok(Some(found));
        }
        cursor = cursor.max(end);
        if cursor >= region_end {
            return Ok(None);
        }
    }

    if cursor < region_end
        && let Some(found) = try_gap(cursor, region_end, align_lba, requested_sectors)?
    {
        return Ok(Some(found));
    }
    Ok(None)
}

fn try_gap(
    gap_start: u64,
    gap_end: u64,
    align_lba: u64,
    requested_sectors: Option<u64>,
) -> Result<Option<(u64, u64)>> {
    let aligned = gap_start
        .div_ceil(align_lba)
        .checked_mul(align_lba)
        .ok_or_else(|| Error::Message("partition alignment overflows".to_string()))?;
    if aligned >= gap_end {
        return Ok(None);
    }
    let available = gap_end - aligned;
    let sectors = requested_sectors.unwrap_or(available);
    if sectors == 0 || sectors > available || sectors > u64::from(u32::MAX) {
        return Ok(None);
    }
    Ok(Some((aligned, sectors)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn disco_sin_firma_mbr_no_tiene_tabla() {
        let data = vec![0u8; 4096];
        let mut cursor = Cursor::new(data.as_slice());
        let state = read_partition_table(&mut cursor, data.len() as u64, 512).unwrap();
        assert_eq!(state, TableState::Absent);
    }

    #[test]
    fn rechaza_tamano_de_sector_invalido() {
        let mut cursor = Cursor::new(vec![0u8; 4096]);
        assert!(read_partition_table(&mut cursor, 4096, 1000).is_err());
        assert!(read_partition_table(&mut cursor, 4096, 256).is_err());
    }
}
