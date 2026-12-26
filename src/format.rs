//! Utilidades de presentación: formato de tamaños y tablas de texto plano.
//!
//! La salida se mantiene sin colores ni dependencias externas para que los
//! scripts y las pruebas puedan compararla con texto literal.

use std::io::{self, Write};

/// Formatea una cantidad de bytes con unidades binarias (1 KB = 1024 B),
/// imitando la nomenclatura que usa DiskPart (KB, MB, GB, TB, PB).
///
/// Se muestra un decimal como máximo y se elimina el `.0` sobrante.
pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }

    let text = format!("{value:.1}");
    let trimmed = text.strip_suffix(".0").unwrap_or(&text);
    format!("{trimmed} {}", UNITS[unit])
}

/// Alineación horizontal de una columna.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Tabla minimalista de texto con columnas de ancho dinámico.
#[derive(Debug)]
pub struct Table {
    columns: Vec<(String, Align)>,
    rows: Vec<Vec<String>>,
}

impl Table {
    /// Crea una tabla a partir de los encabezados y su alineación.
    pub fn new(columns: &[(&str, Align)]) -> Self {
        Self {
            columns: columns
                .iter()
                .map(|(header, align)| ((*header).to_string(), *align))
                .collect(),
            rows: Vec::new(),
        }
    }

    /// Agrega una fila; debe tener exactamente la misma cantidad de celdas.
    pub fn add_row(&mut self, cells: Vec<String>) {
        debug_assert_eq!(
            cells.len(),
            self.columns.len(),
            "la fila de la tabla debe tener una celda por columna"
        );
        self.rows.push(cells);
    }

    /// Dibuja la tabla con sangría de dos espacios, como la salida de DiskPart.
    pub fn render(&self, out: &mut dyn Write) -> io::Result<()> {
        let column_count = self.columns.len();
        let mut widths: Vec<usize> = self
            .columns
            .iter()
            .map(|(header, _)| header.chars().count())
            .collect();

        // El ancho de cada columna es el máximo entre su encabezado y sus celdas.
        for row in &self.rows {
            for (index, cell) in row.iter().enumerate().take(column_count) {
                widths[index] = widths[index].max(cell.chars().count());
            }
        }

        write!(out, "  ")?;
        for (index, (header, align)) in self.columns.iter().enumerate() {
            if index > 0 {
                write!(out, "  ")?;
            }
            write_cell(
                out,
                header,
                widths[index],
                *align,
                index + 1 == column_count,
            )?;
        }
        writeln!(out)?;

        write!(out, "  ")?;
        for (index, width) in widths.iter().enumerate() {
            if index > 0 {
                write!(out, "  ")?;
            }
            write!(out, "{}", "-".repeat(*width))?;
        }
        writeln!(out)?;

        for row in &self.rows {
            write!(out, "  ")?;
            for index in 0..column_count {
                if index > 0 {
                    write!(out, "  ")?;
                }
                let cell = row.get(index).map(String::as_str).unwrap_or("");
                write_cell(
                    out,
                    cell,
                    widths[index],
                    self.columns[index].1,
                    index + 1 == column_count,
                )?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

/// Escribe una celda con su relleno. La última columna alineada a la izquierda
/// no se rellena para no dejar espacios en blanco al final de la línea.
fn write_cell(
    out: &mut dyn Write,
    text: &str,
    width: usize,
    align: Align,
    is_last: bool,
) -> io::Result<()> {
    let padding = " ".repeat(width.saturating_sub(text.chars().count()));
    match (align, is_last) {
        (Align::Left, true) => write!(out, "{text}"),
        (Align::Left, false) => write!(out, "{text}{padding}"),
        (Align::Right, _) => write!(out, "{padding}{text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_size_respeta_unidades_y_decimales() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024 * 260), "260 MB");
        assert_eq!(format_size(500 * 1024 * 1024 * 1024), "500 GB");
    }

    #[test]
    fn table_alinea_columnas_y_genera_separador() {
        let mut table = Table::new(&[("Disk ###", Align::Left), ("Size", Align::Right)]);
        table.add_row(vec!["Disk 0".into(), "256 GB".into()]);
        let mut output = Vec::new();
        table.render(&mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let expected = "  Disk ###    Size\n  --------  ------\n  Disk 0    256 GB\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn ultima_columna_izquierda_no_deja_espacios_finales() {
        let mut table = Table::new(&[("Name", Align::Left), ("Type", Align::Left)]);
        table.add_row(vec!["sda".into(), "disk".into()]);
        let mut output = Vec::new();
        table.render(&mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.lines().all(|line| !line.ends_with(' ')));
    }
}
