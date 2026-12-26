# DiskRust

Clon de **DiskPart** de Windows escrito en Rust para Linux/WSL2. Esta primera
fase implementa la **lectura** de discos: REPL interactivo, modo script,
detección de discos y lectura validada de tablas de particiones **GPT** y
**MBR** (incluidas particiones lógicas en cadena EBR).

## Estado actual

- [x] REPL con gramática estilo DiskPart (`list`, `select`, `detail`, `rescan`, `help`, `exit`).
- [x] Modo script (`--script`), detiene en el primer error con número de línea.
- [x] Backend de imágenes de disco (`--image`, repetible) seguro para WSL2 y pruebas.
- [x] Backend Linux para discos reales usando `/sys/block` y `/dev/*` (solo lectura).
- [x] Lector GPT propio: CRC32 de cabecera y entradas, y respaldo automático en el último LBA.
- [x] Lector MBR propio: primarias, contenedor extendido y cadena de EBR con detección de ciclos.
- [ ] Escritura (crear/borrar particiones, `clean`, formateo, etc.) — próxima fase.

## Requisitos

- Rust con soporte para edition 2024 (probado con `rustc 1.101.0`).
- En modo discos reales: Linux con `/sys/block` y permisos de root para leer
  `/dev/sdX`; sin permisos el disco se lista pero su tabla aparece como
  no disponible.

## Uso

```bash
# Compilar
cargo build

# REPL sobre una imagen (no toca discos reales)
cargo run -- --image disco.img

# Varias imágenes: se listan como Disk 0, Disk 1, ...
cargo run -- --image gpt.img --image mbr.img

# Ejecutar un script y salir (equivalente a diskpart /s)
cargo run -- --image disco.img --script comandos.txt

# Discos reales del sistema (Linux/WSL2)
cargo run
```

Ejemplo de script:

```text
rem Comandos de ejemplo
list disk
select disk 0
list partition
detail disk
select partition 2
detail partition
rescan
exit
```

Comandos disponibles:

| Comando | Descripción |
|---|---|
| `list disk` | Lista los discos disponibles. |
| `list partition` | Lista las particiones del disco seleccionado. |
| `select disk <n>` | Selecciona un disco (reinicia la partición seleccionada). |
| `select partition <n>` | Selecciona una partición del disco seleccionado. |
| `detail disk` | Muestra información detallada del disco seleccionado. |
| `detail partition` | Muestra información detallada de la partición seleccionada. |
| `rescan` | Vuelve a leer discos y particiones; limpia selecciones obsoletas. |
| `help [comando]` | Muestra la ayuda general o la de un comando. |
| `exit` / `quit` | Termina la sesión. |

Las líneas vacías y los comentarios (`rem ...` o `# ...`) se ignoran. Los
comandos no distinguen mayúsculas de minúsculas. La salida de tabla usa texto
plano sin colores para facilitar scripts y comparaciones.

## Arquitectura

```text
src/
  main.rs          Punto de entrada: elige backend y lanza REPL o script.
  cli.rs           Argumentos externos con clap (--image, --script).
  error.rs         Error central con Display/Error implementados a mano.
  model.rs         Dominio: DiskInfo, PartitionTable, Partition, esquemas.
  format.rs        Formato de tamaños y tablas de texto alineadas.
  command.rs       Parser de la gramática DiskPart -> enum Command.
  shell.rs         Estado de sesión, bucle interactivo y ejecución.
  backend/
    mod.rs         Trait Backend (contrato de origen de discos).
    image.rs       Implementación sobre archivos de imagen.
    linux.rs       Implementación sobre /sys/block y /dev/*.
  partition/
    mod.rs         Detección MBR/GPT y lectura por LBA.
    gpt.rs         Parser/validador GPT con respaldo.
    mbr.rs         Parser MBR + EBR.
```

Capas:

1. **`partition`** lee bytes y devuelve tipos de `model`; no conoce el REPL.
2. **`backend`** traduce un origen (imagen o sysfs) a `Vec<DiskInfo>`.
3. **`command`** convierte texto en comandos tipados sin ejecutar nada.
4. **`shell`** une backend + comandos + presentación y mantiene la selección.
5. **`main`** solo cablea las piezas.

Para añadir un comando nuevo: se agrega la variante en `command::Command`, se
parsea en `command::parse` y se maneja en `Shell::execute_line`. Para añadir
operaciones de escritura: se amplía el trait `Backend` con los métodos nuevos
y se implementan en `image.rs` y `linux.rs` sin tocar el parser.

## Decisiones de diseño

- **GPT/MBR propios** en lugar de crates externos: la especificación es
  acotada, se valida con CRC32 y las pruebas cubren respaldo y casos dañados.
- **Aritmética defensiva**: todos los cálculos de LBA usan `u64` con
  `checked_*`; se limitan cantidad y tamaño de entradas para no leer de más
  ante cabeceras maliciosas.
- **Errores separados por capa**: `Usage` para sintaxis, `InvalidPartitionTable`
  para tablas dañadas, `Unavailable` dentro de `TableState` para fallos de
  acceso (por ejemplo, permisos) sin impedir listar el disco.
- **Salida sin dependencias de presentación**: tablas propias y `format_size`
  con unidades binarias etiquetadas como KB/MB/GB al estilo DiskPart.

## Pruebas y calidad

```bash
cargo fmt --check
cargo clippy --all-targets
cargo test
```

La suite incluye 39 pruebas unitarias: parser de comandos, formato de tablas,
GPT válido y corrupto con respaldo, MBR con lógicas y ciclos, backends con
sysfs/imágenes simuladas y flujos completos del shell en modo script e
interactivo.

## Seguridad

Esta fase no modifica discos. Aun así, se recomienda usar `--image` en WSL2
para probar sin privilegios y sin riesgo sobre el disco del sistema.
