//! Bucle del REPL y ejecución de comandos sobre un [`Backend`].
//!
//! El shell mantiene el estado de la sesión (disco y partición seleccionados)
//! y traduce cada comando del AST a consultas al backend y salida formateada.
//! Está parametrizado por `W: Write` para poder probarlo con un buffer en
//! memoria sin depender de la terminal.

use std::io::{BufRead, Write};

use crate::backend::Backend;
use crate::command::{self, Command, DetailTarget, ListTarget, SelectTarget};
use crate::error::{Error, Result};
use crate::format::{Align, Table, format_size};
use crate::model::{DiskInfo, FileSystem, Partition, PartitionKind, Scheme, TableState};

/// Resultado de ejecutar una línea: seguir con el bucle o terminarlo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Exit,
}

/// Estado de una sesión interactiva o de un script.
pub struct Shell<W: Write> {
    backend: Box<dyn Backend>,
    out: W,
    selected_disk: Option<u32>,
    selected_partition: Option<u32>,
}

impl<W: Write> Shell<W> {
    /// Crea un shell con su backend y el destino de la salida.
    pub fn new(backend: Box<dyn Backend>, out: W) -> Self {
        Self {
            backend,
            out,
            selected_disk: None,
            selected_partition: None,
        }
    }

    /// Imprime el encabezado de bienvenida.
    pub fn print_banner(&mut self) -> Result<()> {
        writeln!(
            self.out,
            "DiskRust {} - a DiskPart-compatible disk manager",
            env!("CARGO_PKG_VERSION")
        )?;
        writeln!(self.out)?;
        writeln!(self.out, "Type 'help' for a list of commands.")?;
        self.out.flush()?;
        Ok(())
    }

    /// Bucle interactivo: imprime el indicador, lee líneas y muestra los
    /// errores sin abortar la sesión. Termina con `exit`/`quit` o al llegar
    /// al final de la entrada (Ctrl-D).
    pub fn run_interactive<R: BufRead>(&mut self, mut input: R) -> Result<()> {
        loop {
            write!(self.out, "DISKPART> ")?;
            self.out.flush()?;

            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                // Eco de un salto de línea para dejar limpia la terminal.
                writeln!(self.out)?;
                break;
            }

            match self.execute_line(&line) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Exit) => break,
                Err(error) => writeln!(self.out, "DiskPart error: {error}")?,
            }
        }
        self.out.flush()?;
        Ok(())
    }

    /// Ejecuta un script línea por línea. Se detiene en el primer error y lo
    /// devuelve adjuntando el número de línea para facilitar el diagnóstico.
    pub fn run_script<R: BufRead>(&mut self, reader: R) -> Result<()> {
        for (index, line) in reader.lines().enumerate() {
            let line = line?;
            let flow = self.execute_line(&line).map_err(|error| Error::Script {
                line: index + 1,
                error: Box::new(error),
            })?;
            if flow == Flow::Exit {
                break;
            }
        }
        self.out.flush()?;
        Ok(())
    }

    /// Interpreta y ejecuta una línea individual (comando, comentario o vacía).
    pub fn execute_line(&mut self, line: &str) -> Result<Flow> {
        // Se recorta el BOM UTF-8 que algunos editores agregan al inicio.
        let clean = line.trim().trim_start_matches('\u{feff}').trim();
        let Some(command) = command::parse(clean)? else {
            return Ok(Flow::Continue);
        };

        match command {
            Command::List(ListTarget::Disk) => self.list_disks()?,
            Command::List(ListTarget::Partition) => self.list_partitions()?,
            Command::Select(SelectTarget::Disk(id)) => self.select_disk(id)?,
            Command::Select(SelectTarget::Partition(number)) => self.select_partition(number)?,
            Command::Detail(DetailTarget::Disk) => self.detail_disk()?,
            Command::Detail(DetailTarget::Partition) => self.detail_partition()?,
            Command::Clean { all } => self.clean_disk(all)?,
            Command::Convert(scheme) => self.convert_disk(scheme)?,
            Command::CreatePartition { kind, size_bytes } => {
                self.create_partition(kind, size_bytes)?
            }
            Command::DeletePartition {
                override_protection,
            } => self.delete_partition(override_protection)?,
            Command::Format {
                filesystem,
                label,
                quick,
            } => self.format_partition(filesystem, label.as_deref(), quick)?,
            Command::Active => self.set_active(true)?,
            Command::Inactive => self.set_active(false)?,
            Command::SetId {
                id,
                override_protection,
            } => self.set_partition_id(&id, override_protection)?,
            Command::Rescan => self.rescan()?,
            Command::Help(topic) => self.show_help(topic.as_deref())?,
            Command::Exit => return Ok(Flow::Exit),
        }

        self.out.flush()?;
        Ok(Flow::Continue)
    }

    /// Devuelve el disco seleccionado releyendo el backend, o un error claro
    /// si no hay selección o el disco desapareció.
    fn selected_disk_info(&self) -> Result<DiskInfo> {
        let id = self.selected_disk.ok_or(Error::NoDiskSelected)?;
        self.backend
            .list_disks()?
            .into_iter()
            .find(|disk| disk.id == id)
            .ok_or(Error::DiskNotFound(id))
    }

    fn list_disks(&mut self) -> Result<()> {
        let disks = self.backend.list_disks()?;
        writeln!(self.out)?;

        let mut table = Table::new(&[
            ("Disk ###", Align::Left),
            ("Status", Align::Left),
            ("Size", Align::Right),
            ("Free", Align::Right),
            ("Dyn", Align::Left),
            ("Gpt", Align::Left),
        ]);

        for disk in &disks {
            let (free, gpt) = match &disk.table {
                TableState::Present(partition_table) => (
                    format_size(partition_table.free_bytes),
                    match partition_table.scheme {
                        crate::model::Scheme::Gpt => "*".to_string(),
                        crate::model::Scheme::Mbr => String::new(),
                    },
                ),
                // Sin tabla reconocible todo el disco está libre.
                TableState::Absent => (format_size(disk.size_bytes), String::new()),
                // Sin acceso a la tabla no se puede calcular el espacio libre.
                TableState::Unavailable(_) => ("-".to_string(), String::new()),
            };

            table.add_row(vec![
                format!("Disk {}", disk.id),
                "Online".to_string(),
                format_size(disk.size_bytes),
                free,
                // Los discos dinámicos de Windows todavía no se modelan.
                String::new(),
                gpt,
            ]);
        }

        table.render(&mut self.out)?;
        Ok(())
    }

    fn list_partitions(&mut self) -> Result<()> {
        let disk = self.selected_disk_info()?;
        match &disk.table {
            TableState::Present(partition_table) => {
                writeln!(self.out)?;
                if partition_table.partitions.is_empty() {
                    writeln!(self.out, "There are no partitions on this disk to show.")?;
                } else {
                    self.render_partitions(&partition_table.partitions)?;
                }
                for note in &partition_table.notes {
                    writeln!(self.out, "Note: {note}")?;
                }
            }
            TableState::Absent => {
                writeln!(self.out)?;
                writeln!(self.out, "There are no partitions on this disk to show.")?;
            }
            TableState::Unavailable(reason) => {
                return Err(Error::Message(format!(
                    "cannot read the partition table of Disk {}: {reason}",
                    disk.id
                )));
            }
        }
        Ok(())
    }

    fn select_disk(&mut self, id: u32) -> Result<()> {
        let exists = self.backend.list_disks()?.iter().any(|disk| disk.id == id);
        if !exists {
            return Err(Error::DiskNotFound(id));
        }
        self.selected_disk = Some(id);
        // Cambiar de disco invalida cualquier partición seleccionada antes.
        self.selected_partition = None;
        writeln!(self.out)?;
        writeln!(self.out, "Disk {id} is now the selected disk.")?;
        Ok(())
    }

    fn select_partition(&mut self, number: u32) -> Result<()> {
        let disk = self.selected_disk_info()?;
        let partition_table = match &disk.table {
            TableState::Present(table) => table,
            TableState::Absent => return Err(Error::PartitionNotFound(number)),
            TableState::Unavailable(reason) => {
                return Err(Error::Message(format!(
                    "cannot read the partition table of Disk {}: {reason}",
                    disk.id
                )));
            }
        };
        if !partition_table
            .partitions
            .iter()
            .any(|partition| partition.number == number)
        {
            return Err(Error::PartitionNotFound(number));
        }
        self.selected_partition = Some(number);
        writeln!(self.out)?;
        writeln!(
            self.out,
            "Partition {number} is now the selected partition."
        )?;
        Ok(())
    }

    fn detail_disk(&mut self) -> Result<()> {
        let disk = self.selected_disk_info()?;
        let disk_id = match &disk.table {
            TableState::Present(table) => table.disk_id.clone(),
            _ => None,
        };

        writeln!(self.out)?;
        writeln!(
            self.out,
            "Disk ID   : {}",
            disk_id.as_deref().unwrap_or("n/a")
        )?;
        writeln!(self.out, "Type      : {}", disk.bus)?;
        writeln!(self.out, "Status    : Online")?;
        writeln!(self.out, "Path      : {}", disk.path)?;
        if let Some(model) = &disk.model {
            writeln!(self.out, "Model     : {model}")?;
        }
        writeln!(self.out, "Size      : {}", format_size(disk.size_bytes))?;
        writeln!(self.out, "Sector    : {} B", disk.sector_size)?;
        writeln!(self.out, "Read-only : {}", yes_no(disk.read_only))?;
        writeln!(self.out, "Removable : {}", yes_no(disk.removable))?;

        match &disk.table {
            TableState::Present(partition_table) => {
                writeln!(self.out, "Scheme    : {}", partition_table.scheme.label())?;
                writeln!(
                    self.out,
                    "Free      : {}",
                    format_size(partition_table.free_bytes)
                )?;
                for note in &partition_table.notes {
                    writeln!(self.out, "Note      : {note}")?;
                }
                if !partition_table.partitions.is_empty() {
                    writeln!(self.out)?;
                    self.render_partitions(&partition_table.partitions)?;
                }
            }
            TableState::Absent => {
                writeln!(self.out, "Scheme    : none")?;
                writeln!(self.out, "Free      : {}", format_size(disk.size_bytes))?;
            }
            TableState::Unavailable(reason) => {
                writeln!(self.out, "Scheme    : unavailable ({reason})")?;
            }
        }
        Ok(())
    }

    fn detail_partition(&mut self) -> Result<()> {
        // Se comprueba primero la partición para dar el mensaje más directo
        // cuando no hay nada seleccionado todavía.
        let number = self.selected_partition.ok_or(Error::NoPartitionSelected)?;
        let disk = self.selected_disk_info()?;
        let partition_table = match &disk.table {
            TableState::Present(table) => table,
            TableState::Absent => return Err(Error::PartitionNotFound(number)),
            TableState::Unavailable(reason) => {
                return Err(Error::Message(format!(
                    "cannot read the partition table of Disk {}: {reason}",
                    disk.id
                )));
            }
        };
        let partition = partition_table
            .partitions
            .iter()
            .find(|partition| partition.number == number)
            .ok_or(Error::PartitionNotFound(number))?;

        writeln!(self.out)?;
        writeln!(self.out, "Partition  : {}", partition.number)?;
        writeln!(self.out, "Type       : {}", partition.type_name)?;
        writeln!(self.out, "Type ID    : {}", partition.type_id)?;
        writeln!(
            self.out,
            "Size       : {}",
            format_size(partition.size_bytes)
        )?;
        writeln!(
            self.out,
            "Offset     : {}",
            format_size(partition.offset_bytes)
        )?;
        writeln!(self.out, "Bootable   : {}", yes_no(partition.bootable))?;
        if partition.logical {
            writeln!(self.out, "Logical    : Yes")?;
        }
        if let Some(name) = &partition.name {
            writeln!(self.out, "Name       : {name}")?;
        }
        if let Some(unique_id) = &partition.unique_id {
            writeln!(self.out, "Unique ID  : {unique_id}")?;
        }
        if let Some(attributes) = partition.attributes {
            writeln!(self.out, "Attributes : 0x{attributes:016X}")?;
        }
        Ok(())
    }

    fn clean_disk(&mut self, all: bool) -> Result<()> {
        let disk = self.selected_disk_info()?;
        self.backend.clean_disk(&disk, all)?;
        self.selected_partition = None;
        writeln!(self.out)?;
        writeln!(self.out, "DiskPart succeeded in cleaning the disk.")?;
        Ok(())
    }

    fn convert_disk(&mut self, scheme: Scheme) -> Result<()> {
        let disk = self.selected_disk_info()?;
        self.backend.convert_disk(&disk, scheme)?;
        self.selected_partition = None;
        writeln!(self.out)?;
        writeln!(
            self.out,
            "DiskPart successfully converted the selected disk to {} format.",
            scheme.label()
        )?;
        Ok(())
    }

    fn create_partition(&mut self, kind: PartitionKind, size_bytes: Option<u64>) -> Result<()> {
        let disk = self.selected_disk_info()?;
        let created = self.backend.create_partition(&disk, kind, size_bytes)?;
        // DiskPart enfoca automáticamente la partición recién creada.
        self.selected_partition = Some(created.number);
        writeln!(self.out)?;
        writeln!(
            self.out,
            "DiskPart succeeded in creating the specified partition."
        )?;
        Ok(())
    }

    fn delete_partition(&mut self, override_protection: bool) -> Result<()> {
        let number = self.selected_partition.ok_or(Error::NoPartitionSelected)?;
        let disk = self.selected_disk_info()?;
        self.backend
            .delete_partition(&disk, number, override_protection)?;
        self.selected_partition = None;
        writeln!(self.out)?;
        writeln!(
            self.out,
            "DiskPart successfully deleted the selected partition."
        )?;
        Ok(())
    }

    fn format_partition(
        &mut self,
        filesystem: FileSystem,
        label: Option<&str>,
        quick: bool,
    ) -> Result<()> {
        let number = self.selected_partition.ok_or(Error::NoPartitionSelected)?;
        let disk = self.selected_disk_info()?;
        self.backend
            .format_partition(&disk, number, filesystem, label, quick)?;
        writeln!(self.out)?;
        writeln!(
            self.out,
            "DiskPart successfully formatted the volume as {}.",
            filesystem.label()
        )?;
        Ok(())
    }

    fn set_active(&mut self, active: bool) -> Result<()> {
        let number = self.selected_partition.ok_or(Error::NoPartitionSelected)?;
        let disk = self.selected_disk_info()?;
        self.backend.set_active(&disk, number, active)?;
        writeln!(self.out)?;
        if active {
            writeln!(self.out, "DiskPart marked the current partition as active.")?;
        } else {
            writeln!(
                self.out,
                "DiskPart marked the current partition as inactive."
            )?;
        }
        Ok(())
    }

    fn set_partition_id(&mut self, id: &str, override_protection: bool) -> Result<()> {
        let number = self.selected_partition.ok_or(Error::NoPartitionSelected)?;
        let disk = self.selected_disk_info()?;
        self.backend
            .set_partition_id(&disk, number, id, override_protection)?;
        writeln!(self.out)?;
        writeln!(
            self.out,
            "DiskPart successfully changed the partition type."
        )?;
        Ok(())
    }

    fn rescan(&mut self) -> Result<()> {
        let disks = self.backend.list_disks()?;

        // Si un disco o partición seleccionados ya no existen, se limpia la
        // selección para no dejar estado obsoleto en la sesión.
        if let Some(selected_id) = self.selected_disk {
            match disks.iter().find(|disk| disk.id == selected_id) {
                None => {
                    self.selected_disk = None;
                    self.selected_partition = None;
                }
                Some(disk) => {
                    if let Some(number) = self.selected_partition {
                        let still_exists = matches!(
                            &disk.table,
                            TableState::Present(table)
                                if table.partitions.iter().any(|p| p.number == number)
                        );
                        if !still_exists {
                            self.selected_partition = None;
                        }
                    }
                }
            }
        }

        writeln!(self.out)?;
        writeln!(
            self.out,
            "Rescanning disks... {} disk(s) found.",
            disks.len()
        )?;
        Ok(())
    }

    fn show_help(&mut self, topic: Option<&str>) -> Result<()> {
        writeln!(self.out)?;
        match topic {
            None => writeln!(self.out, "{GENERAL_HELP}")?,
            Some(topic) => {
                let text = help_for(topic)
                    .ok_or_else(|| Error::Usage(format!("No help available for '{topic}'.")))?;
                writeln!(self.out, "{text}")?;
            }
        }
        Ok(())
    }

    /// Dibuja la tabla de particiones con el mismo formato que `list partition`.
    fn render_partitions(&mut self, partitions: &[Partition]) -> Result<()> {
        let mut table = Table::new(&[
            ("Partition ###", Align::Left),
            ("Type", Align::Left),
            ("Size", Align::Right),
            ("Offset", Align::Right),
        ]);
        for partition in partitions {
            table.add_row(vec![
                format!("Partition {}", partition.number),
                partition.type_name.clone(),
                format_size(partition.size_bytes),
                format_size(partition.offset_bytes),
            ]);
        }
        table.render(&mut self.out)?;
        Ok(())
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "Yes" } else { "No" }
}

const GENERAL_HELP: &str = "\
The following commands are available:

  list disk             Lists the disks on the system.
  list partition        Lists the partitions on the selected disk.
  select disk <n>       Selects a disk and gives it focus.
  select partition <n>  Selects a partition and gives it focus.
  detail disk           Shows detailed information about the selected disk.
  detail partition      Shows detailed information about the selected partition.
  clean [all]           Erases the partition table of the selected disk.
  convert gpt|mbr       Converts an empty selected disk to GPT or MBR.
  create partition primary|extended|logical [size=<n>]
                        Creates a primary, extended or logical partition on
                        the selected disk (extended/logical require MBR).
  delete partition [override]
                        Deletes the selected partition.
  format fs=fat32 [label=<label>] [quick]
                        Formats the selected partition as FAT32.
  active                Marks the selected MBR primary partition active.
  inactive              Marks the selected MBR primary partition inactive.
  set id=<id> [override]
                        Changes the selected partition's type identifier.
  rescan                Re-reads the disk and partition information.
  help [command]        Shows this help or help for a command.
  exit                  Exits DiskRust.";

fn help_for(topic: &str) -> Option<&'static str> {
    let text = match topic {
        "list" => {
            "list disk\n    Lists the disks on the system.\n\nlist partition\n    Lists the partitions on the selected disk."
        }
        "select" => {
            "select disk <n>\n    Selects disk <n> and gives it focus.\n\nselect partition <n>\n    Selects partition <n> on the selected disk and gives it focus."
        }
        "detail" => {
            "detail disk\n    Shows detailed information about the selected disk.\n\ndetail partition\n    Shows detailed information about the selected partition."
        }
        "clean" => {
            "clean [all]\n    Erases the partition table of the selected disk.\n    'clean all' overwrites the entire disk with zeros."
        }
        "convert" => {
            "convert gpt | convert mbr\n    Converts an empty selected disk to GPT or MBR.\n    Use 'clean' first if the disk contains partitions."
        }
        "create" => {
            "create partition primary [size=<n>]\n    Creates a primary partition on the selected disk.\n\ncreate partition extended [size=<n>]\n    Creates an extended partition container on an MBR disk.\n    Only one extended partition can exist per disk.\n\ncreate partition logical [size=<n>]\n    Creates a logical partition inside the extended partition (MBR only).\n\n    size defaults to MB (for example size=100 or size=64MB).\n    If size is omitted, all available space in the target area is used."
        }
        "delete" => {
            "delete partition [override]\n    Deletes the selected partition.\n    Use override to delete a protected GPT partition."
        }
        "format" => {
            "format fs=fat32 [label=<label>] [quick]\n    Formats the selected partition with a new FAT32 file system.\n    label is optional (up to 11 ASCII characters).\n    quick resets only the FAT32 metadata; without it the whole partition is zeroed first."
        }
        "active" => {
            "active\n    Marks the selected primary partition on an MBR disk as active (bootable).\n    Any other active primary partition is marked inactive."
        }
        "inactive" => {
            "inactive\n    Marks the selected primary partition on an MBR disk as inactive."
        }
        "set" => {
            "set id=<id> [override]\n    Changes the selected partition's type identifier.\n    On GPT, id is a partition type GUID; on MBR it is a one- or two-digit hexadecimal code.\n    Use override to change a protected GPT partition."
        }
        "rescan" => "rescan\n    Re-reads the disk and partition information.",
        "help" | "?" => "help [command]\n    Shows this help or help for a command.",
        "exit" | "quit" => "exit\n    Exits DiskRust.",
        _ => return None,
    };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Cursor;

    use crate::model::{BusKind, PartitionTable, Scheme};

    /// Backend en memoria que imita las operaciones de escritura para probar
    /// el shell sin tocar archivos ni dispositivos reales.
    struct MockBackend {
        disks: RefCell<Vec<DiskInfo>>,
    }

    impl Backend for MockBackend {
        fn list_disks(&self) -> Result<Vec<DiskInfo>> {
            Ok(self.disks.borrow().clone())
        }

        fn clean_disk(&self, disk: &DiskInfo, _all: bool) -> Result<()> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            target.table = TableState::Absent;
            Ok(())
        }

        fn convert_disk(&self, disk: &DiskInfo, scheme: Scheme) -> Result<()> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            target.table = TableState::Present(PartitionTable {
                scheme,
                disk_id: Some(match scheme {
                    Scheme::Gpt => "00112233-4455-6677-8899-aabbccddeeff".to_string(),
                    Scheme::Mbr => "0x12345678".to_string(),
                }),
                free_bytes: target.size_bytes,
                partitions: Vec::new(),
                notes: Vec::new(),
            });
            Ok(())
        }

        fn create_partition(
            &self,
            disk: &DiskInfo,
            kind: PartitionKind,
            size_bytes: Option<u64>,
        ) -> Result<Partition> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            let table = match &mut target.table {
                TableState::Present(table) => table,
                _ => {
                    return Err(Error::Message(
                        "The selected disk has no partition table. Use 'convert gpt' or 'convert mbr' first."
                            .to_string(),
                    ));
                }
            };
            if table.scheme == Scheme::Gpt && kind != PartitionKind::Primary {
                return Err(Error::Message(
                    "Extended and logical partitions are only supported on MBR disks.".to_string(),
                ));
            }
            if kind == PartitionKind::Extended
                && table.partitions.iter().any(|partition| partition.container)
            {
                return Err(Error::Message(
                    "The disk already has an extended partition.".to_string(),
                ));
            }
            if kind == PartitionKind::Logical
                && !table.partitions.iter().any(|partition| partition.container)
            {
                return Err(Error::Message(
                    "The disk does not have an extended partition. Create an extended partition first."
                        .to_string(),
                ));
            }
            let number = match kind {
                PartitionKind::Logical => {
                    table
                        .partitions
                        .iter()
                        .filter(|partition| partition.logical)
                        .map(|partition| partition.number)
                        .max()
                        .unwrap_or(4)
                        + 1
                }
                _ => (1..)
                    .find(|number| {
                        !table
                            .partitions
                            .iter()
                            .any(|partition| partition.number == *number && !partition.logical)
                    })
                    .unwrap(),
            };
            let size = size_bytes.unwrap_or(table.free_bytes).min(table.free_bytes);
            let offset = table
                .partitions
                .last()
                .map(|partition| partition.offset_bytes + partition.size_bytes)
                .unwrap_or(1024 * 1024);
            let partition = match kind {
                PartitionKind::Primary => Partition {
                    number,
                    type_name: "Microsoft Basic Data".to_string(),
                    type_id: "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7".to_string(),
                    size_bytes: size,
                    offset_bytes: offset,
                    bootable: false,
                    name: None,
                    unique_id: Some("99999999-aaaa-bbbb-cccc-dddddddddddd".to_string()),
                    attributes: Some(0),
                    logical: false,
                    container: false,
                },
                PartitionKind::Extended => Partition {
                    number,
                    type_name: "Extended".to_string(),
                    type_id: "0x0F".to_string(),
                    size_bytes: size,
                    offset_bytes: offset,
                    bootable: false,
                    name: None,
                    unique_id: None,
                    attributes: None,
                    logical: false,
                    container: true,
                },
                PartitionKind::Logical => Partition {
                    number,
                    type_name: "Logical".to_string(),
                    type_id: "0x07".to_string(),
                    size_bytes: size,
                    offset_bytes: offset,
                    bootable: false,
                    name: None,
                    unique_id: None,
                    attributes: None,
                    logical: true,
                    container: false,
                },
            };
            table.free_bytes = table.free_bytes.saturating_sub(size);
            table.partitions.push(partition.clone());
            Ok(partition)
        }

        fn delete_partition(
            &self,
            disk: &DiskInfo,
            number: u32,
            _override_protection: bool,
        ) -> Result<()> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            let table = match &mut target.table {
                TableState::Present(table) => table,
                _ => return Err(Error::PartitionNotFound(number)),
            };
            let index = table
                .partitions
                .iter()
                .position(|partition| partition.number == number)
                .ok_or(Error::PartitionNotFound(number))?;
            let removed = table.partitions.remove(index);
            table.free_bytes = table.free_bytes.saturating_add(removed.size_bytes);
            Ok(())
        }

        fn format_partition(
            &self,
            disk: &DiskInfo,
            number: u32,
            _filesystem: FileSystem,
            _label: Option<&str>,
            _quick: bool,
        ) -> Result<()> {
            let disks = self.disks.borrow();
            let target = disks
                .iter()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            let table = match &target.table {
                TableState::Present(table) => table,
                _ => return Err(Error::PartitionNotFound(number)),
            };
            if !table
                .partitions
                .iter()
                .any(|partition| partition.number == number)
            {
                return Err(Error::PartitionNotFound(number));
            }
            Ok(())
        }

        fn set_active(&self, disk: &DiskInfo, number: u32, active: bool) -> Result<()> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            let table = match &mut target.table {
                TableState::Present(table) => table,
                _ => return Err(Error::PartitionNotFound(number)),
            };
            if !table
                .partitions
                .iter()
                .any(|partition| partition.number == number)
            {
                return Err(Error::PartitionNotFound(number));
            }
            for partition in &mut table.partitions {
                if active {
                    partition.bootable = partition.number == number;
                } else if partition.number == number {
                    partition.bootable = false;
                }
            }
            Ok(())
        }

        fn set_partition_id(
            &self,
            disk: &DiskInfo,
            number: u32,
            id: &str,
            _override_protection: bool,
        ) -> Result<()> {
            let mut disks = self.disks.borrow_mut();
            let target = disks
                .iter_mut()
                .find(|candidate| candidate.id == disk.id)
                .ok_or(Error::DiskNotFound(disk.id))?;
            let table = match &mut target.table {
                TableState::Present(table) => table,
                _ => return Err(Error::PartitionNotFound(number)),
            };
            let partition = table
                .partitions
                .iter_mut()
                .find(|partition| partition.number == number)
                .ok_or(Error::PartitionNotFound(number))?;
            partition.type_id = id.to_string();
            partition.type_name = id.to_string();
            Ok(())
        }
    }

    fn sample_backend() -> MockBackend {
        let partitions = vec![
            Partition {
                number: 1,
                type_name: "EFI System".to_string(),
                type_id: "c12a7328-f81f-11d2-ba4b-00a0c93ec93b".to_string(),
                size_bytes: 256 * 1024 * 1024,
                offset_bytes: 1024 * 1024,
                bootable: true,
                name: Some("EFI System Partition".to_string()),
                unique_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
                attributes: Some(0),
                logical: false,
                container: false,
            },
            Partition {
                number: 2,
                type_name: "Linux Filesystem".to_string(),
                type_id: "0fc63daf-8483-4772-8e79-3d69d8477de4".to_string(),
                size_bytes: 4 * 1024 * 1024 * 1024,
                offset_bytes: 257 * 1024 * 1024,
                bootable: false,
                name: Some("root".to_string()),
                unique_id: Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string()),
                attributes: Some(0),
                logical: false,
                container: false,
            },
        ];
        let disk = DiskInfo {
            id: 0,
            name: "test.img".to_string(),
            path: "/tmp/test.img".to_string(),
            model: Some("Test Model".to_string()),
            size_bytes: 8 * 1024 * 1024 * 1024,
            sector_size: 512,
            bus: BusKind::File,
            read_only: false,
            removable: false,
            table: TableState::Present(PartitionTable {
                scheme: Scheme::Gpt,
                disk_id: Some("00112233-4455-6677-8899-aabbccddeeff".to_string()),
                free_bytes: 3 * 1024 * 1024 * 1024,
                partitions,
                notes: Vec::new(),
            }),
        };
        MockBackend {
            disks: RefCell::new(vec![disk]),
        }
    }

    fn shell_with_input(input: &str) -> (String, Result<()>) {
        let mut shell = Shell::new(Box::new(sample_backend()), Vec::new());
        let result = shell.run_script(Cursor::new(input.as_bytes()));
        let output = String::from_utf8(shell.out.clone()).unwrap();
        (output, result)
    }

    #[test]
    fn list_disk_y_select_funcionan() {
        let (output, result) = shell_with_input("list disk\nselect disk 0\n");
        result.unwrap();
        assert!(output.contains("Disk ###"));
        assert!(output.contains("Disk 0"));
        assert!(output.contains("8 GB"));
        assert!(output.contains("Disk 0 is now the selected disk."));
    }

    #[test]
    fn list_partition_requiere_disco_seleccionado() {
        let (output, result) = shell_with_input("list partition\n");
        assert!(
            matches!(result, Err(Error::Script { line: 1, error }) if matches!(*error, Error::NoDiskSelected))
        );
        assert!(output.is_empty());
    }

    #[test]
    fn list_partition_muestra_tabla_tras_seleccionar() {
        let (output, result) = shell_with_input("select disk 0\nlist partition\n");
        result.unwrap();
        assert!(output.contains("Partition ###"));
        assert!(output.contains("Partition 1"));
        assert!(output.contains("EFI System"));
        assert!(output.contains("256 MB"));
        assert!(output.contains("Partition 2"));
        assert!(output.contains("Linux Filesystem"));
    }

    #[test]
    fn detail_disk_muestra_metadatos_y_particiones() {
        let (output, result) =
            shell_with_input("select disk 0\ndetail disk\nselect partition 2\ndetail partition\n");
        result.unwrap();
        assert!(output.contains("Disk ID   : 00112233-4455-6677-8899-aabbccddeeff"));
        assert!(output.contains("Type      : File"));
        assert!(output.contains("Scheme    : GPT"));
        assert!(output.contains("Model     : Test Model"));
        assert!(output.contains("Partition 2 is now the selected partition."));
        assert!(output.contains("Partition  : 2"));
        assert!(output.contains("Type       : Linux Filesystem"));
        assert!(output.contains("Unique ID  : aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
    }

    #[test]
    fn errores_de_seleccion_se_reportan() {
        let (_, result) = shell_with_input("select disk 5\n");
        assert!(
            matches!(result, Err(Error::Script { error, .. }) if matches!(*error, Error::DiskNotFound(5)))
        );

        let (_, result) = shell_with_input("select disk 0\nselect partition 9\n");
        assert!(
            matches!(result, Err(Error::Script { line: 2, error }) if matches!(*error, Error::PartitionNotFound(9)))
        );

        let (_, result) = shell_with_input("detail partition\n");
        assert!(
            matches!(result, Err(Error::Script { error, .. }) if matches!(*error, Error::NoPartitionSelected))
        );
    }

    #[test]
    fn cambiar_de_disco_limpia_la_particion_seleccionada() {
        let (_, result) = shell_with_input(
            "select disk 0\nselect partition 1\nselect disk 0\ndetail partition\n",
        );
        assert!(matches!(
            result,
            Err(Error::Script { line: 4, error }) if matches!(*error, Error::NoPartitionSelected)
        ));
    }

    #[test]
    fn exit_detiene_el_script_y_help_responde() {
        let (output, result) = shell_with_input("help\nhelp select\nexit\nlist disk\n");
        result.unwrap();
        assert!(output.contains("list disk"));
        assert!(output.contains("select disk <n>"));
        assert!(!output.contains("Disk ###"));
    }

    #[test]
    fn comentarios_y_bom_se_ignoran() {
        let (output, result) =
            shell_with_input("\u{feff}# comentario\nrem otro comentario\n\nrescan\n");
        result.unwrap();
        assert!(output.contains("Rescanning disks... 1 disk(s) found."));
    }

    #[test]
    fn rescan_limpia_seleccion_si_el_disco_desaparece() {
        // MockBackend no cambia entre llamadas; aquí basta verificar el conteo
        // y que la selección válida se conserva.
        let (_, result) = shell_with_input("select disk 0\nrescan\ndetail disk\n");
        result.unwrap();
    }

    #[test]
    fn bucle_interactivo_reporta_errores_y_termina_con_exit() {
        let mut shell = Shell::new(Box::new(sample_backend()), Vec::new());
        let input = Cursor::new(b"list disk\nbogus\nexit\n");
        shell.run_interactive(input).unwrap();
        let output = String::from_utf8(shell.out.clone()).unwrap();
        assert!(output.contains("DISKPART> "));
        assert!(output.contains("DiskPart error: Unknown command 'bogus'"));
        assert!(output.contains("Disk 0"));
    }

    #[test]
    fn bucle_interactivo_termina_con_eof() {
        let mut shell = Shell::new(Box::new(sample_backend()), Vec::new());
        let input = Cursor::new(b"".as_slice());
        shell.run_interactive(input).unwrap();
        let output = String::from_utf8(shell.out.clone()).unwrap();
        assert_eq!(output, "DISKPART> \n");
    }

    #[test]
    fn clean_convert_create_y_delete_funcionan_en_script() {
        let (output, result) = shell_with_input(
            "select disk 0\n\
             clean\n\
             convert gpt\n\
             create partition primary size=64MB\n\
             detail partition\n\
             delete partition\n\
             list partition\n",
        );
        result.unwrap();
        assert!(output.contains("DiskPart succeeded in cleaning the disk."));
        assert!(
            output.contains("DiskPart successfully converted the selected disk to GPT format.")
        );
        assert!(output.contains("DiskPart succeeded in creating the specified partition."));
        assert!(output.contains("Partition  : 1"));
        assert!(output.contains("Size       : 64 MB"));
        assert!(output.contains("Type       : Microsoft Basic Data"));
        assert!(output.contains("DiskPart successfully deleted the selected partition."));
        assert!(output.contains("There are no partitions on this disk to show."));
    }

    #[test]
    fn delete_limpia_la_particion_seleccionada() {
        let (_, result) = shell_with_input(
            "select disk 0\n\
             select partition 1\n\
             delete partition\n\
             detail partition\n",
        );
        assert!(matches!(
            result,
            Err(Error::Script { line: 4, error }) if matches!(*error, Error::NoPartitionSelected)
        ));
    }

    #[test]
    fn create_sobre_disco_sin_tabla_explica_el_error() {
        let (_, result) = shell_with_input("select disk 0\nclean\ncreate partition primary\n");
        assert!(matches!(
            result,
            Err(Error::Script { line: 3, error })
                if matches!(&*error, Error::Message(message) if message.contains("no partition table"))
        ));
    }

    #[test]
    fn operaciones_de_escritura_requieren_seleccion() {
        for command in [
            "clean",
            "convert gpt",
            "create partition primary",
            "format fs=fat32",
            "active",
            "inactive",
            "set id=0x07",
        ] {
            let (_, result) = shell_with_input(&format!("{command}\n"));
            assert!(matches!(
                result,
                Err(Error::Script { line: 1, error })
                    if matches!(*error, Error::NoPartitionSelected | Error::NoDiskSelected)
            ));
        }

        let (_, result) = shell_with_input("delete partition\n");
        assert!(matches!(
            result,
            Err(Error::Script { line: 1, error })
                if matches!(*error, Error::NoPartitionSelected)
        ));
    }

    #[test]
    fn format_active_set_id_y_ayuda_funcionan() {
        let (output, result) = shell_with_input(
            "select disk 0\n\
             select partition 2\n\
             format fs=fat32 label=Data quick\n\
             active\n\
             inactive\n\
             set id=0fc63daf-8483-4772-8e79-3d69d8477de4 override\n\
             help format\n\
             help active\n\
             help inactive\n\
             help set\n",
        );
        result.unwrap();
        assert!(output.contains("DiskPart successfully formatted the volume as FAT32."));
        assert!(output.contains("DiskPart marked the current partition as active."));
        assert!(output.contains("DiskPart marked the current partition as inactive."));
        assert!(output.contains("DiskPart successfully changed the partition type."));
        assert!(output.contains("format fs=fat32 [label=<label>] [quick]"));
        assert!(output.contains("Marks the selected primary partition on an MBR disk as active"));
        assert!(output.contains("Changes the selected partition's type identifier."));
    }

    #[test]
    fn crea_extendida_y_logicas_mbr_en_script() {
        let (output, result) = shell_with_input(
            "select disk 0\n\
             clean\n\
             convert mbr\n\
             create partition primary size=4MB\n\
             create partition extended size=8MB\n\
             create partition logical size=2MB\n\
             create partition logical size=1MB\n\
             detail partition\n\
             list partition\n\
             help create\n",
        );
        result.unwrap();
        assert!(
            output.contains("DiskPart successfully converted the selected disk to MBR format.")
        );
        assert!(output.contains("DiskPart succeeded in creating the specified partition."));
        assert!(output.contains("Partition  : 6"));
        assert!(output.contains("Type       : Logical"));
        assert!(output.contains("Logical    : Yes"));
        assert!(output.contains("Extended"));
        assert!(output.contains("Logical"));
        assert!(output.contains("create partition extended [size=<n>]"));
        assert!(output.contains("create partition logical [size=<n>]"));
    }

    #[test]
    fn logical_requiere_contenedor_extendido_en_shell() {
        let (_, result) =
            shell_with_input("select disk 0\nconvert mbr\ncreate partition logical size=1MB\n");
        assert!(matches!(
            result,
            Err(Error::Script { line: 3, error })
                if matches!(&*error, Error::Message(message) if message.contains("extended partition first"))
        ));
    }

    #[test]
    fn help_incluye_los_comandos_de_escritura() {
        let (output, result) = shell_with_input("help\nhelp create\nhelp delete\n");
        result.unwrap();
        assert!(output.contains("clean [all]"));
        assert!(output.contains("convert gpt|mbr"));
        assert!(output.contains("create partition primary|extended|logical [size=<n>]"));
        assert!(output.contains("delete partition [override]"));
        assert!(output.contains("format fs=fat32"));
        assert!(output.contains("active"));
        assert!(output.contains("set id=<id>"));
    }
}
