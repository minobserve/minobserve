//! Reads the metrics of the machine from the kernel, with the names that node_exporter gives them.

use std::{
    collections::HashSet,
    ffi::CString,
    fmt::{Display, Write},
    fs, io, mem,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const CPU_MODES: [&str; 8] = [
    "user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal",
];
const MEMORY: [&str; 8] = [
    "MemTotal",
    "MemFree",
    "MemAvailable",
    "Buffers",
    "Cached",
    "SReclaimable",
    "SwapTotal",
    "SwapFree",
];
/// With the columns of /proc/net/dev.
const NETWORK: [(&str, usize); 8] = [
    ("receive_bytes", 0),
    ("receive_packets", 1),
    ("receive_errs", 2),
    ("receive_drop", 3),
    ("transmit_bytes", 8),
    ("transmit_packets", 9),
    ("transmit_errs", 10),
    ("transmit_drop", 11),
];
/// With the columns of /proc/diskstats after the name, and what one is in the unit of the metric.
const DISK: [(&str, usize, f64); 5] = [
    ("reads_completed", 0, 1.0),
    ("read_bytes", 2, 512.0),
    ("writes_completed", 4, 1.0),
    ("written_bytes", 6, 512.0),
    ("io_time_seconds", 9, 1e-3),
];
/// These are always full.
const READ_ONLY: [&str; 4] = ["squashfs", "erofs", "iso9660", "udf"];

/// What a scrape of the machine gives, in the text format of Prometheus.
#[derive(Default)]
struct Text(String);

impl Text {
    fn put(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        self.0.push_str(name);
        for (i, (label, text)) in labels.iter().enumerate() {
            let text = text.replace('\\', "\\\\").replace('"', "\\\"");
            let text = text.replace('\n', "\\n");
            let start = if i == 0 { '{' } else { ',' };
            write!(self.0, "{start}{label}=\"{text}\"").expect("a String takes all");
        }
        let end = if labels.is_empty() { "" } else { "}" };
        writeln!(self.0, "{end} {value}").expect("a String takes all");
    }
}

/// A machine whose files are below `root`, which is not `/` if a container has them elsewhere.
pub struct System {
    root: PathBuf,
}

impl System {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn read(&self, path: &str) -> Result<String, String> {
        let path = self.root.join(path);
        fs::read_to_string(&path).map_err(|e| format!("{} cannot be read: {e}", path.display()))
    }

    /// In a container, only the first process of the machine shows its network and mounts.
    fn read_of_first(&self, file: &str) -> Result<String, String> {
        self.read(&format!("proc/1/{file}"))
            .or_else(|_| self.read(&format!("proc/self/{file}")))
    }

    pub fn name(&self) -> Option<String> {
        // the kernel gives a container the name of the container
        ["etc/hostname", "proc/sys/kernel/hostname"]
            .iter()
            .filter_map(|path| self.read(path).ok())
            .map(|name| name.trim().to_string())
            .find(|name| !name.is_empty())
    }

    /// Returns the metrics, and why some of them are missing.
    pub fn scrape(&self) -> (String, Vec<String>) {
        let mut out = Text::default();
        let results = [
            self.read("proc/stat").map(|text| cpu(&mut out, &text)),
            self.read("proc/loadavg").map(|text| load(&mut out, &text)),
            self.read("proc/meminfo")
                .map(|text| memory(&mut out, &text)),
            self.read_of_first("net/dev")
                .map(|text| network(&mut out, &text)),
            self.read("proc/diskstats")
                .map(|text| self.disks(&mut out, &text)),
            self.read_of_first("mountinfo")
                .map(|text| self.file_systems(&mut out, &text)),
        ];
        let errors = results.into_iter().filter_map(Result::err).collect();
        (out.0, errors)
    }

    fn disks(&self, out: &mut Text, text: &str) {
        for line in text.lines() {
            let mut parts = line.split_whitespace().skip(2);
            let Some(name) = parts.next() else { continue };
            // partitions are not there
            let is_disk = self.root.join("sys/block").join(name).exists();
            if !is_disk || ["loop", "ram", "zram"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let values: Vec<f64> = parts.map_while(|part| part.parse().ok()).collect();
            for (metric, column, unit) in DISK {
                if let Some(value) = values.get(column) {
                    let metric = format!("node_disk_{metric}_total");
                    out.put(&metric, &[("device", name)], value * unit);
                }
            }
        }
    }

    fn file_systems(&self, out: &mut Text, text: &str) {
        let mut seen = HashSet::new();
        for mount in text.lines().filter_map(parse_mount) {
            // A network drive or a FUSE program that hangs would hang the agent.
            let is_local = mount.device.starts_with('/') || mount.kind == "zfs";
            if !is_local || mount.kind.starts_with("fuse") || READ_ONLY.contains(&mount.kind) {
                continue;
            }
            let path = self.root.join(mount.path.trim_start_matches('/'));
            // This mount can be hidden by a later one, or be missing in the container.
            let is_there = mount.kind == "btrfs"
                || fs::metadata(&path).is_ok_and(|m| is_device(m.dev(), mount.number));
            if !is_there || seen.contains(mount.number) {
                continue;
            }
            let Ok(stat) = stat_file_system(&path) else {
                continue;
            };
            seen.insert(mount.number);
            let labels = [
                ("device", mount.device.as_str()),
                ("fstype", mount.kind),
                ("mountpoint", mount.path.as_str()),
            ];
            let block = stat.f_frsize as f64;
            let is_read_only = stat.f_flag & libc::ST_RDONLY != 0;
            for (name, value) in [
                ("size_bytes", stat.f_blocks as f64 * block),
                ("free_bytes", stat.f_bfree as f64 * block),
                ("avail_bytes", stat.f_bavail as f64 * block),
                ("files", stat.f_files as f64),
                ("files_free", stat.f_ffree as f64),
                ("readonly", f64::from(u8::from(is_read_only))),
            ] {
                out.put(&format!("node_filesystem_{name}"), &labels, value);
            }
        }
    }
}

fn cpu(out: &mut Text, text: &str) {
    // SAFETY: only reads a constant
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let name = parts.next().unwrap_or_default();
        if name == "btime" {
            out.put("node_boot_time_seconds", &[], parts.next().unwrap_or("NaN"));
        }
        // the line without a number is the sum
        let Some(number) = name.strip_prefix("cpu").filter(|n| !n.is_empty()) else {
            continue;
        };
        for (mode, value) in CPU_MODES.iter().zip(parts) {
            if let Ok(value) = value.parse::<f64>() {
                let labels = [("cpu", number), ("mode", mode)];
                out.put("node_cpu_seconds_total", &labels, value / ticks);
            }
        }
    }
}

fn load(out: &mut Text, text: &str) {
    for (minutes, value) in [1, 5, 15].iter().zip(text.split_whitespace()) {
        out.put(&format!("node_load{minutes}"), &[], value);
    }
}

fn memory(out: &mut Text, text: &str) {
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_end_matches(" kB").parse::<u64>();
        if let (true, Ok(value)) = (MEMORY.contains(&name), value) {
            out.put(&format!("node_memory_{name}_bytes"), &[], value * 1024);
        }
    }
}

fn network(out: &mut Text, text: &str) {
    for line in text.lines() {
        // the lines of the heading have no colon
        let Some((name, values)) = line.rsplit_once(':') else {
            continue;
        };
        let name = name.trim();
        // each container has one of these, and a new one with each start
        if ["veth", "cali", "lxc"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let values: Vec<_> = values.split_whitespace().collect();
        for (metric, column) in NETWORK {
            if let Some(value) = values.get(column) {
                let metric = format!("node_network_{metric}_total");
                out.put(&metric, &[("device", name)], value);
            }
        }
    }
}

struct Mount<'a> {
    /// As in `8:1`.
    number: &'a str,
    path: String,
    kind: &'a str,
    device: String,
}

/// Reads a line like `28 1 254:0 / /data rw,relatime shared:1 - ext4 /dev/vda rw`.
fn parse_mount(line: &str) -> Option<Mount<'_>> {
    let (mount, source) = line.split_once(" - ")?;
    let mut mount = mount.split(' ').skip(2);
    let mut source = source.split(' ');
    Some(Mount {
        number: mount.next()?,
        path: unescape(mount.nth(1)?),
        kind: source.next()?,
        device: unescape(source.next()?),
    })
}

/// The kernel writes a space as `\040`.
fn unescape(text: &str) -> String {
    let mut bytes = vec![];
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let code = after.get(..3).filter(|_| *first == b'\\');
        let code = code.and_then(|code| std::str::from_utf8(code).ok());
        match code.and_then(|code| u8::from_str_radix(code, 8).ok()) {
            Some(byte) => {
                bytes.push(byte);
                rest = &after[3..];
            }
            None => {
                bytes.push(*first);
                rest = after;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn is_device(device: u64, number: &str) -> bool {
    number == format!("{}:{}", libc::major(device), libc::minor(device))
}

fn stat_file_system(path: &Path) -> io::Result<libc::statvfs> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: zeros are a valid value of this struct
    let mut stat = unsafe { mem::zeroed() };
    // SAFETY: the path ends with a zero, and the struct is there for the whole call
    match unsafe { libc::statvfs(path.as_ptr(), &mut stat) } {
        0 => Ok(stat),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(write: impl Fn(&mut Text)) -> String {
        let mut out = Text::default();
        write(&mut out);
        out.0
    }

    #[test]
    fn converts_to_base_units() {
        let stat = "cpu  3 3 3 3\ncpu0 100 0 50 1000 7 0 0 1 0 0\nbtime 1700000000\n";
        let cpu = text(|out| cpu(out, stat));
        assert!(cpu.contains("node_cpu_seconds_total{cpu=\"0\",mode=\"system\"} 0.5\n"));
        assert!(cpu.contains("mode=\"steal\"} 0.01\nnode_boot_time_seconds 1700000000\n"));
        assert_eq!(cpu.lines().count(), 9);
        let memory = text(|out| memory(out, "MemTotal:  2 kB\nHugePages_Total: 3\n"));
        assert_eq!(memory, "node_memory_MemTotal_bytes 2048\n");
        let load = text(|out| load(out, "0.10 0.20 0.30 1/154 28164\n"));
        assert_eq!(load, "node_load1 0.10\nnode_load5 0.20\nnode_load15 0.30\n");
    }

    #[test]
    fn leaves_out_the_networks_of_containers() {
        let dev = "Inter-|   Receive  |  Transmit\n face |bytes    |bytes\n\
                   \x20 eth0:1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16\n\
                   veth1: 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16\n";
        let network = text(|out| network(out, dev));
        assert_eq!(network.lines().count(), 8);
        assert!(network.contains("node_network_receive_drop_total{device=\"eth0\"} 4\n"));
        assert!(network.contains("node_network_transmit_bytes_total{device=\"eth0\"} 9\n"));
    }

    #[test]
    fn reads_mounts_with_spaces() {
        let line = r"28 1 8:1 /a /my\040disk\134 rw shared:1 master:2 - ext4 /dev/sda1 rw";
        let mount = parse_mount(line).unwrap();
        assert_eq!((mount.number, mount.kind), ("8:1", "ext4"));
        assert_eq!((&*mount.path, &*mount.device), (r"/my disk\", "/dev/sda1"));
        assert!(parse_mount("28 1 8:1").is_none());
    }

    #[test]
    fn reports_disks_and_file_systems_once() {
        let dir = tempfile::tempdir().unwrap();
        let system = System::new(dir.path().into());
        for path in ["sys/block/sda", "sys/block/loop0", "proc/1", "etc", "data"] {
            fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        let disk = "8 0 sda 1 0 2 0 3 0 4 0 0 5000 0\n8 1 sda1 1 0 2 0 3 0 4 0 0 5 0\n\
                    7 0 loop0 1 0 2 0 3 0 4 0 0 5 0\n";
        fs::write(dir.path().join("proc/diskstats"), disk).unwrap();
        fs::write(dir.path().join("etc/hostname"), "edge-1\n").unwrap();
        let device = fs::metadata(dir.path()).unwrap().dev();
        let number = format!("{}:{}", libc::major(device), libc::minor(device));
        let mounts = format!(
            "1 0 999:9 / / rw - ext4 /dev/hidden rw\n1 0 {number} / /data rw - ext4 /dev/sda rw\n\
             1 0 {number} / /etc rw - ext4 /dev/sda rw\n1 0 0:9 / / rw - nfs4 host:/x rw\n"
        );
        fs::write(dir.path().join("proc/1/mountinfo"), mounts).unwrap();
        let (text, errors) = system.scrape();
        assert_eq!(system.name().unwrap(), "edge-1");
        assert!(text.contains("node_disk_written_bytes_total{device=\"sda\"} 2048\n"));
        assert!(text.contains("node_disk_io_time_seconds_total{device=\"sda\"} 5\n"));
        let size = "node_filesystem_size_bytes{device=\"/dev/sda\",fstype=\"ext4\",\
                    mountpoint=\"/data\"}";
        assert!(text.contains(size), "{text}");
        assert_eq!((text.lines().count(), errors.len()), (5 + 6, 4));
    }
}
