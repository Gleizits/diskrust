//! Detección y lectura de tablas de particiones.
//!
//! El punto de entrada es [`read_partition_table`]: lee el primer sector, mira
//! si hay MBR protectivo (GPT) o un MBR clásico y delega en el módulo
//! correspondiente. Los parsers trabajan sobre cualquier `Read + Seek` para
//! poder probarlos con imágenes en memoria además de con archivos reales.

pub mod gpt;
pub mod mbr;

use std::io::{Read, Seek, SeekFrom};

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
    if (sector_size as usize) < MBR_BYTES || !sector_size.is_power_of_two() {
        return Err(Error::Message(format!(
            "unsupported sector size: {sector_size} bytes"
        )));
    }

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
