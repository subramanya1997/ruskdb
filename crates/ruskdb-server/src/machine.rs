//! The machine this node runs on, as far as it tells: about memory and load
//! only Linux does, under `/proc`.

use std::fs::read_to_string;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    pub free: u64,
}

impl Memory {
    pub fn used_percent(&self) -> u64 {
        100 - (self.free.min(self.total) * 100).checked_div(self.total).unwrap_or(100)
    }
}

/// The space of a file system, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    pub total: u64,
    pub free: u64,
    /// What this process may use of what is free.
    pub available: u64,
}

impl Disk {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
}

/// The file system that a directory is on, or will be on once it exists.
pub fn disk(dir: &Path) -> Option<Disk> {
    let dir = dir.ancestors().find(|dir| dir.is_dir())?;
    let space = fs4::statvfs(dir).ok()?;
    Some(Disk { total: space.total_space(), free: space.free_space(), available: space.available_space() })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Machine {
    /// Over one, five and fifteen minutes.
    pub load: Option<[f64; 3]>,
    pub memory: Option<Memory>,
}

fn read_load(text: &str) -> Option<[f64; 3]> {
    let mut numbers = text.split_whitespace().map(|number| number.parse().ok());
    Some([numbers.next()??, numbers.next()??, numbers.next()??])
}

fn read_memory(text: &str) -> Option<Memory> {
    let of = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        let kilobytes: u64 = line.trim_start_matches(':').trim().strip_suffix("kB")?.trim().parse().ok()?;
        kilobytes.checked_mul(1024)
    };
    Some(Memory { total: of("MemTotal")?, free: of("MemAvailable")? })
}

pub fn look() -> Machine {
    Machine {
        load: read_to_string("/proc/loadavg").ok().and_then(|text| read_load(&text)),
        memory: read_to_string("/proc/meminfo").ok().and_then(|text| read_memory(&text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_of_a_directory_to_be() {
        let dir = tempfile::tempdir().unwrap();
        let space = disk(&dir.path().join("a/b")).unwrap();
        assert!(space.total > 0 && space.available <= space.free && space.free <= space.total, "{space:?}");
    }

    #[test]
    fn what_linux_says() {
        assert_eq!(read_load("0.53 0.66 1.84 2/345 6789\n"), Some([0.53, 0.66, 1.84]));
        assert_eq!(read_load("0.53 x"), None);
        let memory = read_memory("MemTotal:  4000 kB\nMemFree:  10 kB\nMemAvailable:  1000 kB\n").unwrap();
        assert_eq!((memory.total, memory.used_percent()), (4_096_000, 75));
        assert_eq!(read_memory("MemTotal: 4000 kB"), None);
        assert_eq!(Memory { total: 0, free: 0 }.used_percent(), 0);
    }
}
