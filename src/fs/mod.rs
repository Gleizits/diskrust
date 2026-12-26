//! Creación de sistemas de archivos propios.
//!
//! Cada submodulo escribe la estructura de un sistema de archivos concreto
//! sobre una particion ya existente, sin modificar la tabla de particiones ni
//! depender de utilidades externas.

pub mod fat32;
