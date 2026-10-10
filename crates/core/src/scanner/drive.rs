//! How many exiftool readers a card scan may run at once (#272).
//!
//! `metadata::extract_batch` runs up to eight exiftool processes side by side, which suits an
//! SSD or a NAS. On a spinning disk, or any drive behind USB, eight readers seek against each
//! other and the scan slows down instead of speeding up. [`readers_for`] picks one reader
//! when the source's block device is rotational or on USB, and the caller's default when the
//! device is not known to be either — an unknown device never lowers today's parallelism.
//!
//! The probe is injectable ([`DriveProbe`]) so the decision is tested without hardware;
//! [`SysProbe`] is the Linux one, reading `/proc/self/mountinfo` and `/sys/block`.

use std::path::{Path, PathBuf};

/// What is known about the device a path lives on. `None`: not known (not Linux, a network or
/// FUSE filesystem with no block device behind it, an unreadable sysfs).
pub trait DriveProbe {
    /// Whether the device is a spinning disk (`queue/rotational`).
    fn rotational(&self, path: &Path) -> Option<bool>;
    /// Whether the device is attached over USB.
    fn usb(&self, path: &Path) -> Option<bool>;
}

/// Readers a scan of `path` may run at once: one on a rotational or USB device, else `default`.
pub fn readers_for(probe: &dyn DriveProbe, path: &Path, default: usize) -> usize {
    if probe.rotational(path) == Some(true) || probe.usb(path) == Some(true) {
        1
    } else {
        default.max(1)
    }
}

/// The default reader count for a scan of `path`: today's (`metadata::extract_batch`'s cap
/// of 8, bounded by the cores) unless [`SysProbe`] finds a rotational or USB device.
pub fn card_readers(path: &Path) -> usize {
    readers_for(&SysProbe, path, crate::metadata::light::default_readers())
}

/// The Linux probe.
pub struct SysProbe;

impl DriveProbe for SysProbe {
    fn rotational(&self, path: &Path) -> Option<bool> {
        let disk = disk_of(path)?;
        let text = std::fs::read_to_string(disk.join("queue/rotational")).ok()?;
        Some(text.trim() == "1")
    }

    fn usb(&self, path: &Path) -> Option<bool> {
        let disk = disk_of(path)?;
        Some(is_usb_path(&disk))
    }
}

/// A sysfs device path is on USB when one of its components is a USB bus or port node
/// (`usb2`, `2-1`'s parent chain always passes through `usbN`).
fn is_usb_path(sys_path: &Path) -> bool {
    sys_path.components().any(|c| {
        let c = c.as_os_str().to_string_lossy();
        c.strip_prefix("usb").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// `dev_t` split as glibc's `major()`/`minor()` do.
pub fn major_minor(dev: u64) -> (u64, u64) {
    (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff), (dev & 0xff) | ((dev >> 12) & !0xff))
}

/// The sysfs directory of the whole disk under `path`: the device of the filesystem it is on,
/// from its `st_dev`, or — for a filesystem with an anonymous device number (btrfs
/// subvolumes, FUSE) — from the mount's source in `/proc/self/mountinfo`; a partition is
/// replaced by its disk, and a device-mapper device by its first backing device.
fn disk_of(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    let (major, minor) = major_minor(meta.dev());
    let sys = if major != 0 {
        std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?
    } else {
        let source = mount_source(path)?;
        let name = std::fs::canonicalize(&source).ok()?.file_name()?.to_owned();
        std::fs::canonicalize(Path::new("/sys/class/block").join(name)).ok()?
    };
    Some(whole_disk(sys, 0))
}

fn whole_disk(sys: PathBuf, depth: u32) -> PathBuf {
    let sys = if sys.join("partition").exists() { sys.parent().map(Path::to_path_buf).unwrap_or(sys) } else { sys };
    if depth < 4 {
        if let Some(backing) = std::fs::read_dir(sys.join("slaves"))
            .ok()
            .and_then(|mut d| d.find_map(|e| e.ok()))
            .and_then(|e| std::fs::canonicalize(e.path()).ok())
        {
            return whole_disk(backing, depth + 1);
        }
    }
    sys
}

/// The `/dev/…` source of the mount holding `path` (canonical).
fn mount_source(path: &Path) -> Option<PathBuf> {
    let path = std::fs::canonicalize(path).ok()?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    block_source_in(&mountinfo, &path)
}

/// The mount that actually contains `path` — the longest mount point prefixing it, over
/// **all** mounts, network, FUSE and tmpfs included — and its source when that is a `/dev`
/// block device. A path on a mount with no block device (cifs, nfs, fuse, tmpfs) is `None`:
/// unknown, never the enclosing local disk it merely sits under.
fn block_source_in(mountinfo: &str, path: &Path) -> Option<PathBuf> {
    let mut best: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else { continue };
        let (Some(mount_point), Some(source)) = (before.split(' ').nth(4), after.split(' ').nth(1)) else { continue };
        let mount_point = unescape(mount_point);
        if path.starts_with(&mount_point) {
            let len = mount_point.len();
            if best.is_none_or(|(l, _)| len >= l) {
                best = Some((len, source));
            }
        }
    }
    best.map(|(_, source)| source).filter(|s| s.starts_with("/dev/")).map(PathBuf::from)
}

/// mountinfo escapes space, tab, newline and backslash as `\040`-style octal.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
            let n = (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(n);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Option<bool>, Option<bool>);

    impl DriveProbe for Fake {
        fn rotational(&self, _: &Path) -> Option<bool> {
            self.0
        }
        fn usb(&self, _: &Path) -> Option<bool> {
            self.1
        }
    }

    // --- reader count by drive (#272) ---

    #[test]
    fn a_rotational_or_usb_device_gets_one_reader_and_anything_else_the_default() {
        let p = Path::new("/card");
        assert_eq!(readers_for(&Fake(Some(true), Some(false)), p, 8), 1, "rotational");
        assert_eq!(readers_for(&Fake(Some(false), Some(true)), p, 8), 1, "USB flash or SSD");
        assert_eq!(readers_for(&Fake(Some(true), Some(true)), p, 8), 1, "a USB hard drive");
        assert_eq!(readers_for(&Fake(Some(false), Some(false)), p, 8), 8, "an internal SSD");
        assert_eq!(readers_for(&Fake(None, None), p, 8), 8, "unknown: today's parallelism");
        assert_eq!(readers_for(&Fake(None, Some(false)), p, 6), 6);
        assert_eq!(readers_for(&Fake(Some(false), None), p, 0), 1, "never zero readers");
    }

    #[test]
    fn usb_is_recognised_by_a_bus_node_in_the_sysfs_path() {
        let usb = Path::new("/sys/devices/pci0000:00/0000:00:01.2/0000:02:00.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdc");
        let sata = Path::new("/sys/devices/pci0000:00/0000:00:01.1/ata1/host0/target0:0:0/0:0:0:0/block/sda");
        let nvme = Path::new("/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0/nvme0n1");
        assert!(is_usb_path(usb));
        assert!(!is_usb_path(sata));
        assert!(!is_usb_path(nvme));
        assert!(!is_usb_path(Path::new("/sys/devices/pci0000:00/usbhid/x")), "usbhid is not a bus node");
    }

    #[test]
    fn a_device_number_splits_as_glibc_does() {
        // /dev/sdc1 is 8:33, /dev/nvme0n1 is 259:0.
        assert_eq!(major_minor((8 << 8) | 33), (8, 33));
        assert_eq!(major_minor(259 << 8), (259, 0));
        assert_eq!(major_minor(0), (0, 0));
    }

    // --- which mount holds a path (#272 review M1) ---

    const MOUNTINFO: &str = "\
25 1 0:23 / / rw,relatime - btrfs /dev/nvme0n1p2 rw,subvolid=5
26 25 0:24 / /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvolid=256
27 26 0:60 / /home/u/ZimaCube rw,relatime - cifs //zima/share rw,vers=3.0
28 25 0:61 / /run/media/u/My\\040Passport rw,nosuid - exfat /dev/sdc1 rw,iocharset=utf8
29 25 0:62 / /dev/shm rw,nosuid - tmpfs tmpfs rw
30 25 0:63 / /proc rw - proc proc rw
";

    #[test]
    fn a_mount_without_a_block_device_is_unknown_not_the_disk_it_sits_under() {
        let source = |p: &str| block_source_in(MOUNTINFO, Path::new(p));
        assert_eq!(source("/home/u/ZimaCube/2026/raw"), None, "a NAS under a local /home");
        assert_eq!(source("/dev/shm/x"), None, "tmpfs");
        assert_eq!(source("/proc/self"), None);
        assert_eq!(source("/home/u/Pictures"), Some(PathBuf::from("/dev/nvme0n1p2")), "the enclosing disk itself");
        assert_eq!(
            source("/run/media/u/My Passport/DCIM"),
            Some(PathBuf::from("/dev/sdc1")),
            "an escaped mount point is unescaped",
        );
        assert_eq!(source("/home/u/ZimaCubeX"), Some(PathBuf::from("/dev/nvme0n1p2")), "a prefix is by component");
    }

    #[test]
    fn mountinfo_escapes_are_undone() {
        assert_eq!(unescape("/run/media/me/My\\040Passport"), "/run/media/me/My Passport");
        assert_eq!(unescape("/plain"), "/plain");
    }
}
