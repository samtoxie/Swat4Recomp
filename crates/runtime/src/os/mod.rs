//! Everything that depends on the host system. The rest of the runtime must not call it directly.
//!
//! Both files offer the same functions:
//! - memory: `map_at`, `map_low`, `unmap`, `discard`, `readable`, `reserve_table`, `map_code`
//! - waiting: `wait_address`, `wake_address`
//! - libraries: `open_library`, `symbol`
//! - process: `install_fault_handler`, `watch_stop`, `exit_after`
//! - other: `utc_offset`, `random`, `memory_file`, `make_writable`, `data_dir`
//! - `net`: sockets, with guest arguments and Winsock error codes
#[cfg(unix)]
mod linux;
#[cfg(unix)]
pub use linux::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
