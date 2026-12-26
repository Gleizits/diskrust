//! Gramática del REPL: convierte una línea de texto en un comando tipado.
//!
//! Se mantiene separada de la ejecución (`shell`) para poder probar la
//! sintaxis sin tocar discos y para añadir comandos nuevos sin modificar el
//! bucle interactivo. La sintaxis imita a DiskPart: verbos en inglés, sin
//! distinción de mayúsculas/minúsculas y argumentos separados por espacios.

use crate::error::{Error, Result};

/// Comando ya interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    List(ListTarget),
    Select(SelectTarget),
    Detail(DetailTarget),
    Rescan,
    Help(Option<String>),
    Exit,
}

/// Objeto que se desea listar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListTarget {
    Disk,
    Partition,
}

/// Objeto que se desea seleccionar y su número.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectTarget {
    Disk(u32),
    Partition(u32),
}

/// Objeto del que se desea información detallada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTarget {
    Disk,
    Partition,
}

/// Interpreta una línea del REPL o de un script.
///
/// Devuelve `Ok(None)` para líneas vacías o comentarios (`rem ...`, `# ...`),
/// que el llamador debe ignorar sin considerarlas errores.
pub fn parse(line: &str) -> Result<Option<Command>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }

    let tokens: Vec<&str> = line.split_whitespace().collect();
    let verb = tokens[0].to_ascii_lowercase();

    // `rem` es la palabra reservada de comentarios en los scripts de DiskPart.
    if verb == "rem" {
        return Ok(None);
    }

    let command = match verb.as_str() {
        "list" => parse_list(&tokens)?,
        "select" => parse_select(&tokens)?,
        "detail" => parse_detail(&tokens)?,
        "rescan" => {
            expect_len(&tokens, 1, "Usage: rescan")?;
            Command::Rescan
        }
        "help" | "?" => {
            if tokens.len() > 2 {
                return Err(usage("Usage: help [command]"));
            }
            Command::Help(tokens.get(1).map(|topic| topic.to_ascii_lowercase()))
        }
        "exit" | "quit" => {
            expect_len(&tokens, 1, "Usage: exit")?;
            Command::Exit
        }
        other => {
            return Err(usage(&format!(
                "Unknown command '{other}'. Type 'help' for a list of commands."
            )));
        }
    };

    Ok(Some(command))
}

fn parse_list(tokens: &[&str]) -> Result<Command> {
    if tokens.len() != 2 {
        return Err(usage("Usage: list disk | list partition"));
    }
    let target = match tokens[1].to_ascii_lowercase().as_str() {
        "disk" => ListTarget::Disk,
        "partition" => ListTarget::Partition,
        other => {
            return Err(usage(&format!(
                "Invalid object '{other}'. Usage: list disk | list partition"
            )));
        }
    };
    Ok(Command::List(target))
}

fn parse_select(tokens: &[&str]) -> Result<Command> {
    if tokens.len() != 3 {
        return Err(usage("Usage: select disk <n> | select partition <n>"));
    }
    let number = parse_number(tokens[2])?;
    let target = match tokens[1].to_ascii_lowercase().as_str() {
        "disk" => SelectTarget::Disk(number),
        "partition" => SelectTarget::Partition(number),
        other => {
            return Err(usage(&format!(
                "Invalid object '{other}'. Usage: select disk <n> | select partition <n>"
            )));
        }
    };
    Ok(Command::Select(target))
}

fn parse_detail(tokens: &[&str]) -> Result<Command> {
    if tokens.len() != 2 {
        return Err(usage("Usage: detail disk | detail partition"));
    }
    let target = match tokens[1].to_ascii_lowercase().as_str() {
        "disk" => DetailTarget::Disk,
        "partition" => DetailTarget::Partition,
        other => {
            return Err(usage(&format!(
                "Invalid object '{other}'. Usage: detail disk | detail partition"
            )));
        }
    };
    Ok(Command::Detail(target))
}

fn parse_number(token: &str) -> Result<u32> {
    token
        .parse::<u32>()
        .map_err(|_| usage(&format!("Invalid number '{token}'.")))
}

fn expect_len(tokens: &[&str], expected: usize, message: &str) -> Result<()> {
    if tokens.len() == expected {
        Ok(())
    } else {
        Err(usage(message))
    }
}

fn usage(message: &str) -> Error {
    Error::Usage(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignora_lineas_vacias_y_comentarios() {
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("   \t ").unwrap(), None);
        assert_eq!(parse("rem comentario del script").unwrap(), None);
        assert_eq!(parse("# otro comentario").unwrap(), None);
    }

    #[test]
    fn acepta_comandos_sin_distincion_de_mayusculas() {
        assert_eq!(
            parse("LIST DISK").unwrap(),
            Some(Command::List(ListTarget::Disk))
        );
        assert_eq!(
            parse("List Partition").unwrap(),
            Some(Command::List(ListTarget::Partition))
        );
        assert_eq!(
            parse("SeLeCt DiSk 0").unwrap(),
            Some(Command::Select(SelectTarget::Disk(0)))
        );
        assert_eq!(
            parse("select partition 12").unwrap(),
            Some(Command::Select(SelectTarget::Partition(12)))
        );
        assert_eq!(
            parse("detail disk").unwrap(),
            Some(Command::Detail(DetailTarget::Disk))
        );
        assert_eq!(
            parse("detail partition").unwrap(),
            Some(Command::Detail(DetailTarget::Partition))
        );
        assert_eq!(parse("rescan").unwrap(), Some(Command::Rescan));
        assert_eq!(parse("exit").unwrap(), Some(Command::Exit));
        assert_eq!(parse("quit").unwrap(), Some(Command::Exit));
        assert_eq!(parse("?").unwrap(), Some(Command::Help(None)));
        assert_eq!(
            parse("help select").unwrap(),
            Some(Command::Help(Some("select".into())))
        );
    }

    #[test]
    fn rechaza_comandos_invalidos_con_mensaje_de_uso() {
        assert!(matches!(parse("bogus"), Err(Error::Usage(_))));
        assert!(matches!(parse("list"), Err(Error::Usage(_))));
        assert!(matches!(parse("list volume"), Err(Error::Usage(_))));
        assert!(matches!(parse("select disk"), Err(Error::Usage(_))));
        assert!(matches!(parse("select disk abc"), Err(Error::Usage(_))));
        assert!(matches!(parse("select disk -1"), Err(Error::Usage(_))));
        assert!(matches!(parse("select disk 0 extra"), Err(Error::Usage(_))));
        assert!(matches!(parse("detail"), Err(Error::Usage(_))));
        assert!(matches!(parse("rescan now"), Err(Error::Usage(_))));
        assert!(matches!(parse("exit now"), Err(Error::Usage(_))));
        assert!(matches!(parse("help a b"), Err(Error::Usage(_))));
    }
}
