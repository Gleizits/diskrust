//! Gramática del REPL: convierte una línea de texto en un comando tipado.
//!
//! Se mantiene separada de la ejecución (`shell`) para poder probar la
//! sintaxis sin tocar discos y para añadir comandos nuevos sin modificar el
//! bucle interactivo. La sintaxis imita a DiskPart: verbos en inglés, sin
//! distinción de mayúsculas/minúsculas y argumentos separados por espacios.

use crate::error::{Error, Result};
use crate::model::{FileSystem, PartitionKind, Scheme};
use crate::size::parse_size;

/// Comando ya interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    List(ListTarget),
    Select(SelectTarget),
    Detail(DetailTarget),
    Clean {
        all: bool,
    },
    Convert(Scheme),
    CreatePartition {
        kind: PartitionKind,
        size_bytes: Option<u64>,
    },
    DeletePartition {
        override_protection: bool,
    },
    Format {
        filesystem: FileSystem,
        label: Option<String>,
        quick: bool,
    },
    Active,
    Inactive,
    SetId {
        id: String,
        override_protection: bool,
    },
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
        "clean" => parse_clean(&tokens)?,
        "convert" => parse_convert(&tokens)?,
        "create" => parse_create(&tokens)?,
        "delete" => parse_delete(&tokens)?,
        "format" => parse_format(&tokens)?,
        "active" => {
            expect_len(&tokens, 1, "Usage: active")?;
            Command::Active
        }
        "inactive" => {
            expect_len(&tokens, 1, "Usage: inactive")?;
            Command::Inactive
        }
        "set" => parse_set(&tokens)?,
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

fn parse_clean(tokens: &[&str]) -> Result<Command> {
    match tokens {
        [_] => Ok(Command::Clean { all: false }),
        [_, option] if option.eq_ignore_ascii_case("all") => Ok(Command::Clean { all: true }),
        _ => Err(usage("Usage: clean [all]")),
    }
}

fn parse_convert(tokens: &[&str]) -> Result<Command> {
    if tokens.len() != 2 {
        return Err(usage("Usage: convert gpt | convert mbr"));
    }
    let scheme = match tokens[1].to_ascii_lowercase().as_str() {
        "gpt" => Scheme::Gpt,
        "mbr" => Scheme::Mbr,
        other => {
            return Err(usage(&format!(
                "Invalid partition style '{other}'. Usage: convert gpt | convert mbr"
            )));
        }
    };
    Ok(Command::Convert(scheme))
}

fn parse_create(tokens: &[&str]) -> Result<Command> {
    const USAGE: &str = "Usage: create partition primary|extended|logical [size=<n>]";
    if tokens.len() < 3 || !tokens[1].eq_ignore_ascii_case("partition") {
        return Err(usage(USAGE));
    }

    let kind = match tokens[2].to_ascii_lowercase().as_str() {
        "primary" => PartitionKind::Primary,
        "extended" => PartitionKind::Extended,
        "logical" => PartitionKind::Logical,
        other => {
            return Err(usage(&format!(
                "Invalid partition type '{other}'. Usage: create partition primary|extended|logical [size=<n>]"
            )));
        }
    };

    let mut size_bytes = None;
    for token in &tokens[3..] {
        let Some((key, value)) = token.split_once('=') else {
            return Err(usage(USAGE));
        };
        if !key.eq_ignore_ascii_case("size") || value.is_empty() {
            return Err(usage(USAGE));
        }
        if size_bytes.is_some() {
            return Err(usage("The size option was specified more than once."));
        }
        size_bytes = Some(parse_size(value)?);
    }

    Ok(Command::CreatePartition { kind, size_bytes })
}

fn parse_delete(tokens: &[&str]) -> Result<Command> {
    match tokens {
        [_, target] if target.eq_ignore_ascii_case("partition") => Ok(Command::DeletePartition {
            override_protection: false,
        }),
        [_, target, option]
            if target.eq_ignore_ascii_case("partition")
                && option.eq_ignore_ascii_case("override") =>
        {
            Ok(Command::DeletePartition {
                override_protection: true,
            })
        }
        _ => Err(usage("Usage: delete partition [override]")),
    }
}

fn parse_format(tokens: &[&str]) -> Result<Command> {
    const USAGE: &str = "Usage: format fs=fat32 [label=<label>] [quick]";
    if tokens.len() < 2 {
        return Err(usage(USAGE));
    }

    let mut filesystem = None;
    let mut label = None;
    let mut quick = false;
    for token in &tokens[1..] {
        if token.eq_ignore_ascii_case("quick") {
            if quick {
                return Err(usage("The quick option was specified more than once."));
            }
            quick = true;
            continue;
        }
        let Some((key, value)) = token.split_once('=') else {
            return Err(usage(USAGE));
        };
        if value.is_empty() {
            return Err(usage(USAGE));
        }
        if key.eq_ignore_ascii_case("fs") {
            if filesystem.is_some() {
                return Err(usage("The fs option was specified more than once."));
            }
            filesystem = Some(match value.to_ascii_lowercase().as_str() {
                "fat32" => FileSystem::Fat32,
                other => {
                    return Err(usage(&format!(
                        "Unsupported file system '{other}'. Only fs=fat32 is currently supported."
                    )));
                }
            });
        } else if key.eq_ignore_ascii_case("label") {
            if label.is_some() {
                return Err(usage("The label option was specified more than once."));
            }
            label = Some(value.to_string());
        } else {
            return Err(usage(USAGE));
        }
    }

    let Some(filesystem) = filesystem else {
        return Err(usage(
            "The 'fs' option is required. Usage: format fs=fat32 [label=<label>] [quick]",
        ));
    };
    Ok(Command::Format {
        filesystem,
        label,
        quick,
    })
}

fn parse_set(tokens: &[&str]) -> Result<Command> {
    const USAGE: &str = "Usage: set id=<id> [override]";
    if tokens.len() < 2 || tokens.len() > 3 {
        return Err(usage(USAGE));
    }
    let Some((key, value)) = tokens[1].split_once('=') else {
        return Err(usage(USAGE));
    };
    if !key.eq_ignore_ascii_case("id") || value.is_empty() {
        return Err(usage(USAGE));
    }
    let override_protection = match tokens.get(2) {
        None => false,
        Some(option) if option.eq_ignore_ascii_case("override") => true,
        Some(_) => return Err(usage(USAGE)),
    };
    Ok(Command::SetId {
        id: value.to_string(),
        override_protection,
    })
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
        assert_eq!(parse("clean").unwrap(), Some(Command::Clean { all: false }));
        assert_eq!(
            parse("CLEAN ALL").unwrap(),
            Some(Command::Clean { all: true })
        );
        assert_eq!(
            parse("convert gpt").unwrap(),
            Some(Command::Convert(Scheme::Gpt))
        );
        assert_eq!(
            parse("CONVERT MBR").unwrap(),
            Some(Command::Convert(Scheme::Mbr))
        );
        assert_eq!(
            parse("create partition primary").unwrap(),
            Some(Command::CreatePartition {
                kind: PartitionKind::Primary,
                size_bytes: None
            })
        );
        assert_eq!(
            parse("create partition primary size=16MB").unwrap(),
            Some(Command::CreatePartition {
                kind: PartitionKind::Primary,
                size_bytes: Some(16 * 1024 * 1024)
            })
        );
        assert_eq!(
            parse("CREATE PARTITION EXTENDED size=8MB").unwrap(),
            Some(Command::CreatePartition {
                kind: PartitionKind::Extended,
                size_bytes: Some(8 * 1024 * 1024)
            })
        );
        assert_eq!(
            parse("create partition logical").unwrap(),
            Some(Command::CreatePartition {
                kind: PartitionKind::Logical,
                size_bytes: None
            })
        );
        assert_eq!(
            parse("delete partition").unwrap(),
            Some(Command::DeletePartition {
                override_protection: false
            })
        );
        assert_eq!(
            parse("delete partition OVERRIDE").unwrap(),
            Some(Command::DeletePartition {
                override_protection: true
            })
        );
        assert_eq!(
            parse("format fs=fat32").unwrap(),
            Some(Command::Format {
                filesystem: FileSystem::Fat32,
                label: None,
                quick: false
            })
        );
        assert_eq!(
            parse("FORMAT label=Data fs=FAT32 quick").unwrap(),
            Some(Command::Format {
                filesystem: FileSystem::Fat32,
                label: Some("Data".to_string()),
                quick: true
            })
        );
        assert_eq!(parse("active").unwrap(), Some(Command::Active));
        assert_eq!(parse("INACTIVE").unwrap(), Some(Command::Inactive));
        assert_eq!(
            parse("set id=0x0C").unwrap(),
            Some(Command::SetId {
                id: "0x0C".to_string(),
                override_protection: false
            })
        );
        assert_eq!(
            parse("SET ID=0fc63daf-8483-4772-8e79-3d69d8477de4 OVERRIDE").unwrap(),
            Some(Command::SetId {
                id: "0fc63daf-8483-4772-8e79-3d69d8477de4".to_string(),
                override_protection: true
            })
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
        assert!(matches!(parse("clean now"), Err(Error::Usage(_))));
        assert!(matches!(parse("clean all extra"), Err(Error::Usage(_))));
        assert!(matches!(parse("convert"), Err(Error::Usage(_))));
        assert!(matches!(parse("convert fat32"), Err(Error::Usage(_))));
        assert!(matches!(parse("create partition"), Err(Error::Usage(_))));
        assert!(matches!(
            parse("create partition bogus"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("create partition primary size=0"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("create partition logical size=1MB size=2MB"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("create partition extended offset=1MB"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(parse("delete"), Err(Error::Usage(_))));
        assert!(matches!(parse("delete disk"), Err(Error::Usage(_))));
        assert!(matches!(
            parse("delete partition force"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(parse("format"), Err(Error::Usage(_))));
        assert!(matches!(parse("format quick"), Err(Error::Usage(_))));
        assert!(matches!(parse("format fs=ext4"), Err(Error::Usage(_))));
        assert!(matches!(
            parse("format fs=fat32 fs=fat32"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("format fs=fat32 label=A label=B"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("format fs=fat32 quick quick"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("format fs=fat32 label="),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse("format fs=fat32 unit=512"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(parse("active now"), Err(Error::Usage(_))));
        assert!(matches!(parse("inactive now"), Err(Error::Usage(_))));
        assert!(matches!(parse("set"), Err(Error::Usage(_))));
        assert!(matches!(parse("set id="), Err(Error::Usage(_))));
        assert!(matches!(parse("set id 0x07"), Err(Error::Usage(_))));
        assert!(matches!(parse("set id=0x07 force"), Err(Error::Usage(_))));
        assert!(matches!(parse("rescan now"), Err(Error::Usage(_))));
        assert!(matches!(parse("exit now"), Err(Error::Usage(_))));
        assert!(matches!(parse("help a b"), Err(Error::Usage(_))));
    }
}
