# DiskRust

Clon de **DiskPart** de Windows escrito en Rust para Linux/WSL2. Incluye REPL
interactivo, modo script, lectura validada de tablas **GPT** y **MBR**,
operaciones de escritura sobre la tabla de particiones y formateo **FAT32**
propio, tanto en imágenes de disco como en dispositivos de bloque reales.

## Estado actual

- [x] REPL con gramática estilo DiskPart (`list`, `select`, `detail`, `rescan`, `help`, `exit`).
- [x] Modo script (`--script`), detiene en el primer error con número de línea.
- [x] Backend de imágenes de disco (`--image`, repetible) seguro para WSL2 y pruebas.
- [x] Backend Linux para discos reales usando `/sys/block` y `/dev/*`.
- [x] Lector GPT propio: CRC32 de cabecera y entradas, y respaldo automático en el último LBA.
- [x] Lector MBR propio: primarias, contenedor extendido y cadena de EBR con detección de ciclos.
- [x] `clean` / `clean all` para borrar la tabla de particiones.
- [x] `convert gpt` / `convert mbr` sobre discos vacíos.
- [x] `create partition primary|extended|logical [size=<n>]` en GPT y MBR.
- [x] `delete partition [override]` en GPT y MBR, incluidas lógicas y extendidas.
- [x] `format fs=fat32 [label=<label>] [quick]` con BPB, FSInfo, copia de respaldo y dos FAT propias.
- [x] `active` / `inactive` para particiones primarias MBR (un único activo).
- [x] `set id=<id> [override]` para cambiar el tipo en GPT (GUID) y MBR (hex).
- [ ] Sistemas de archivos adicionales (ext4, NTFS/exFAT), volúmenes y atributos GPT avanzados.

### Próximas fases

- **Fase 5:** redimensionado (`shrink` / `extend`) y ajuste del sistema de archivos.
- **Fase 6:** sistemas de archivos adicionales (ext4, NTFS/exFAT), volúmenes y asignación/montaje.
- **Fase 7:** atributos GPT avanzados, nombres/uniqueid y salida JSON/auditoría.

## Requisitos

- Rust con soporte para edition 2024 (probado con `rustc 1.101.0`).
- En modo discos reales: Linux con `/sys/block` y permisos de root para leer
  y escribir `/dev/sdX`; sin permisos el disco se lista pero su tabla aparece
  como no disponible y las escrituras fallan con un error claro.
- El único sistema de archivos que DiskRust crea actualmente es FAT32; no
  monta volúmenes ni invoca utilidades externas de formateo.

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

Ejemplo de script de solo lectura:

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

Ejemplo de creación, formateo y ajuste de una tabla GPT:

```text
rem Borra la tabla anterior y crea una GPT nueva
select disk 0
clean
convert gpt
create partition primary size=16MB
create partition primary
select partition 1
format fs=fat32 label=DATA quick
set id=0fc63daf-8483-4772-8e79-3d69d8477de4
list partition
detail disk
```

Ejemplo de particionado MBR con partición activa:

```text
select disk 0
convert mbr
create partition primary size=4MB
create partition primary size=4MB
select partition 1
active
select partition 2
set id=0x0c
list partition
```

Ejemplo de contenedor extendido y particiones lógicas MBR:

```text
select disk 0
convert mbr
create partition primary size=4MB
create partition extended size=100MB
create partition logical size=40MB
create partition logical
select partition 6
format fs=fat32 label=LOGICAL quick
list partition
```

> **Precaución:** `clean`, `convert`, `create`, `delete`, `format` y `set`
> modifican el disco. `format` sin `quick` pone a cero toda la partición. En
> WSL2 o en pruebas use siempre `--image`; en discos reales revise dos veces el
> número de disco seleccionado antes de ejecutar una operación destructiva.

Comandos disponibles:

| Comando | Descripción |
|---|---|
| `list disk` | Lista los discos disponibles. |
| `list partition` | Lista las particiones del disco seleccionado. |
| `select disk <n>` | Selecciona un disco (reinicia la partición seleccionada). |
| `select partition <n>` | Selecciona una partición del disco seleccionado. |
| `detail disk` | Muestra información detallada del disco seleccionado. |
| `detail partition` | Muestra información detallada de la partición seleccionada. |
| `clean [all]` | Borra la tabla del disco seleccionado. `clean` pone a cero el primer y último MiB; `clean all` borra todo el disco. |
| `convert gpt` / `convert mbr` | Convierte el disco seleccionado (debe estar vacío; use `clean` antes). |
| `create partition primary|extended|logical [size=<n>]` | Crea una partición primaria, un contenedor extendido o una partición lógica; si omite `size` usa todo el hueco libre disponible. `extended` y `logical` solo se admiten en MBR; `logical` requiere un contenedor extendido previo. |
| `delete partition [override]` | Borra la partición seleccionada; `override` permite borrar una partición GPT protegida. |
| `format fs=fat32 [label=<label>] [quick]` | Formatea la partición seleccionada como FAT32. `label` admite hasta 11 caracteres ASCII; `quick` solo reinicia los metadatos (sin `quick` se pone a cero toda la partición antes). |
| `active` / `inactive` | Marca o desmarca como arrancable una partición primaria MBR; no se admite en GPT, lógicas ni contenedores extendidos. |
| `set id=<id> [override]` | Cambia el tipo de la partición seleccionada: GUID de tipo GPT o código hexadecimal MBR (por ejemplo `0x0C`). `override` permite cambiar una partición GPT protegida. |
| `rescan` | Vuelve a leer discos y particiones; limpia selecciones obsoletas. |
| `help [comando]` | Muestra la ayuda general o la de un comando. |
| `exit` / `quit` | Termina la sesión. |

Las líneas vacías y los comentarios (`rem ...` o `# ...`) se ignoran. Los
comandos no distinguen mayúsculas de minúsculas. La salida de tabla usa texto
plano sin colores para facilitar scripts y comparaciones.

### Detalles de escritura

- **Tamaños:** sin sufijo se interpretan como MB (`size=100` = 100 MB). Se
  aceptan `B`, `KB`, `MB`, `GB`, `TB` (y sus variantes `KiB`, `MiB`, etc.),
  siempre con unidades binarias (1 MB = 1024 × 1024 bytes).
- **Alineación:** las particiones nuevas se alinean a 1 MiB cuando el disco
  tiene espacio suficiente; en imágenes muy pequeñas se alinean a un sector.
- **Tipo por defecto:** GPT usa el GUID de Microsoft Basic Data; MBR usa el
  código `0x07`.
- **Selección automática:** al crear una partición queda seleccionada para
  poder usar `detail partition` o `delete partition` de inmediato.
- **GPT:** cada escritura regenera el MBR protectivo, ambas cabeceras y ambas
  copias del arreglo de entradas con CRC32 válidos. Los números de partición
  corresponden a la ranura GPT y se reutiliza la primera ranura libre.
- **MBR:** se conserva el código de arranque y la firma de disco existentes
  al crear o borrar particiones. Solo puede existir un contenedor extendido
  (tipo `0x0F`), que se inicializa con un EBR vacío válido. Las particiones
  lógicas se numeran desde 5, tienen su propio EBR en la cadena y sus datos se
  alinean cuando el hueco lo permite; la primera lógica reutiliza el EBR
  inicial del contenedor. Al borrar una lógica se reconstruye la cadena EBR
  conservando las posiciones de datos y se renumeran las restantes desde 5. Al
  borrar el contenedor extendido se eliminan también sus EBR.
- **Protección GPT:** una partición con el bit 0 de atributos (partición
  requerida) necesita `override` tanto en `delete partition override` como en
  `set id=<id> override`.
- **FAT32:** se escribe un diseño válido con 32 sectores reservados, sector de
  arranque con BPB, FSInfo en el sector 1 (y respaldo en el 7), copia del
  arranque en el sector 6, dos tablas FAT idénticas y un cluster raíz vacío.
  El tamaño de cluster se ajusta al volumen con el límite estándar de 65,525
  clusters mínimos; se admiten sectores lógicos de 512, 1024, 2048 y 4096
  bytes. La etiqueta se normaliza a mayúsculas y se rellena a 11 bytes, y
  `format` nunca escribe fuera de los límites de la partición.
- **Formateo completo vs. rápido:** `quick` solo reinicia los metadatos de
  FAT32 (reservados, FATs y cluster raíz); sin `quick` se sobrescribe con
  ceros toda la partición antes de escribir la estructura FAT32.
- **`active` / `inactive`:** solo afectan a particiones primarias MBR de las
  cuatro ranuras. Al activar una partición se quita el bit `0x80` de cualquier
  otra primaria; el resto del MBR se conserva.
- **`set id`:** en GPT valida que el GUID sea válido y no nulo y actualiza el
  nombre descriptivo conocido; en MBR acepta códigos hexadecimales de uno o
  dos dígitos. En MBR no se permite convertir una primaria en extendida ni
  usar `0x00`/`0xEE`, las lógicas actualizan solo su EBR y el contenedor
  extendido solo admite otro código extendido.
- **Discos reales:** tras escribir se hace `fsync` y se solicita al kernel
  releer la tabla con `BLKRRPART` (el ioctl es best-effort; si el disco está
  en uso puede requerir `rescan` o reiniciar).

## Arquitectura

```text
src/
  main.rs          Punto de entrada: elige backend y lanza REPL o script.
  cli.rs           Argumentos externos con clap (--image, --script).
  error.rs         Error central con Display/Error implementados a mano.
  model.rs         Dominio: DiskInfo, PartitionTable, Partition, esquemas.
  size.rs          Interpretación de tamaños (MB por defecto, unidades binarias).
  format.rs        Formato de tamaños y tablas de texto alineadas.
  command.rs       Parser de la gramática DiskPart -> enum Command.
  ops.rs           Clean, convert, create primary/extended/logical, delete, format, active y set id.
  shell.rs         Estado de sesión, bucle interactivo y ejecución.
  fs/
    mod.rs         Módulo de creación de sistemas de archivos.
    fat32.rs       Generador FAT32 (BPB, FSInfo, copia, FATs y raíz).
  backend/
    mod.rs         Trait Backend (consulta y operaciones de escritura).
    image.rs       Implementación sobre archivos de imagen.
    linux.rs       Implementación sobre /sys/block y /dev/*.
  partition/
    mod.rs         Detección, geometría y helpers de lectura/escritura por LBA.
    gpt.rs         Lector/escritor GPT con CRC32 y respaldo.
    mbr.rs         Lector/escritor MBR + EBR.
```

Capas:

1. **`partition`** lee y escribe bytes y devuelve tipos de `model`; no conoce
   el REPL ni los backends.
2. **`fs`** construye sistemas de archivos dentro de una partición usando los
   helpers de `partition`; tampoco conoce el REPL ni los backends.
3. **`ops`** implementa las mutaciones de alto nivel sobre `Read + Write + Seek`
   y decide entre GPT y MBR; tampoco conoce el REPL.
4. **`backend`** traduce un origen (imagen o sysfs/dispositivo) a `Vec<DiskInfo>`
   y abre el recurso en lectura/escritura para delegar en `ops`.
5. **`command`** convierte texto en comandos tipados sin ejecutar nada.
6. **`shell`** une backend + comandos + presentación y mantiene la selección.
7. **`main`** solo cablea las piezas.

Para añadir un comando nuevo: se agrega la variante en `command::Command`, se
parsea en `command::parse` y se maneja en `Shell::execute_line`. Para una nueva
operación de escritura: se implementa la lógica en `ops`/`partition`, se añade
el método al trait `Backend` y se implementa en `image.rs` y `linux.rs`.

## Decisiones de diseño

- **GPT/MBR propios** en lugar de crates externos: la especificación es
  acotada, se valida con CRC32 y las pruebas cubren respaldo y casos dañados.
- **Disposición GPT estándar al escribir:** 128 entradas de 128 bytes. Las
  escrituras regeneran ambas copias; si una partición existente no cabe en el
  rango utilizable estándar o se solapa, la operación se rechaza en lugar de
  corromper la tabla.
- **Aritmética defensiva**: todos los cálculos de LBA usan `u64` con
  `checked_*`; se limitan cantidad y tamaño de entradas para no leer de más
  ante cabeceras maliciosas o discos MBR demasiado grandes.
- **Errores separados por capa**: `Usage` para sintaxis, `InvalidPartitionTable`
  para tablas dañadas, `Unavailable` dentro de `TableState` para fallos de
  acceso (por ejemplo, permisos) sin impedir listar el disco.
- **Salida sin dependencias de presentación**: tablas propias y `format_size`
  con unidades binarias etiquetadas como KB/MB/GB al estilo DiskPart.

## Pruebas y calidad

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

La suite incluye 74 pruebas unitarias: parser de comandos, interpretación de
tamaños, formato de tablas, GPT válido/corrupto con respaldo, MBR con lógicas
y ciclos, escritura GPT/MBR en memoria, creación de primarias, extendida y
lógicas MBR, borrado de lógicas y contenedores, geometría FAT32 y formateo
completo/rápido, `active`/`inactive`, `set id`, backends con sysfs/imágenes
simuladas y flujos completos del shell en modo script e interactivo. Las
imágenes GPT y MBR generadas también se validaron manualmente con `sgdisk -v`
y `sfdisk -V`; el sistema FAT32 se comprobó con `blkid -p` y `file -s` sobre la
partición extraída.

## Seguridad

Los comandos de escritura modifican la tabla de particiones de forma
irreversible sin respaldo automático. Use `--image` en WSL2 para probar sin
privilegios y sin riesgo sobre el disco del sistema. `clean all` sobrescribe
todo el disco con ceros y puede tardar mucho en discos grandes.
