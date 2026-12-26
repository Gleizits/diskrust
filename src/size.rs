//! Interpretación de tamaños escritos por el usuario.
//!
//! DiskPart usa el sufijo de unidad opcional; cuando no hay sufijo, el número
//! se interpreta como megabytes (por ejemplo `size=100` son 100 MB). Las
//! unidades son binarias: 1 KB = 1024 B, 1 MB = 1024² B, etc.

use crate::error::{Error, Result};

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;
const TB: u64 = GB * 1024;

/// Convierte un texto como `512`, `16MB`, `1gb` o `4096B` a bytes.
///
/// Se rechazan valores vacíos, cero, negativos, decimales, unidades
/// desconocidas y desbordamientos de `u64`.
pub fn parse_size(input: &str) -> Result<u64> {
    let text = input.trim();
    if text.is_empty() {
        return Err(Error::Usage("Invalid size: value is empty.".to_string()));
    }

    // Separar la parte numérica del sufijo alfabético.
    let digit_count = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(digit_count);
    if digits.is_empty() || suffix.starts_with('+') || suffix.starts_with('-') {
        return Err(Error::Usage(format!("Invalid size '{input}'.")));
    }

    let value: u64 = digits
        .parse()
        .map_err(|_| Error::Usage(format!("Invalid size '{input}'.")))?;
    if value == 0 {
        return Err(Error::Usage(format!(
            "Invalid size '{input}': value must be greater than zero."
        )));
    }

    let multiplier = match suffix.to_ascii_uppercase().as_str() {
        "" | "MB" | "MIB" => MB,
        "B" => 1,
        "KB" | "KIB" => KB,
        "GB" | "GIB" => GB,
        "TB" | "TIB" => TB,
        _ => return Err(Error::Usage(format!("Invalid size unit in '{input}'."))),
    };

    value
        .checked_mul(multiplier)
        .ok_or_else(|| Error::Usage(format!("Size '{input}' is too large.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreta_unidades_binarias_y_mb_por_defecto() {
        assert_eq!(parse_size("1").unwrap(), 1024 * 1024);
        assert_eq!(parse_size("512B").unwrap(), 512);
        assert_eq!(parse_size("4kb").unwrap(), 4096);
        assert_eq!(parse_size("16MB").unwrap(), 16 * 1024 * 1024);
        assert_eq!(parse_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("1tb").unwrap(), 1024 * 1024 * 1024 * 1024);
    }

    #[test]
    fn rechaza_valores_invalidos() {
        assert!(parse_size("").is_err());
        assert!(parse_size("0").is_err());
        assert!(parse_size("-10MB").is_err());
        assert!(parse_size("1.5GB").is_err());
        assert!(parse_size("10XB").is_err());
        assert!(parse_size("MB").is_err());
        assert!(parse_size("999999999999999999999999TB").is_err());
    }
}
