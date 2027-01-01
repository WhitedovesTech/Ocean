//! What kind of computer this is, as Node's `ServerEnvironmentMachine` tells:
//! asked of macOS and Linux, and not of Windows.

use std::sync::LazyLock;

const KINDS: &[&str] = &[
    "server",
    "cloud",
    "linux",
    "desktop",
    "laptop",
    "mac-mini",
    "mac-studio",
];

/// Virtual machines read as cloud whatever their chassis.
const VIRTUALIZATION_MARKERS: &[&str] = &[
    "qemu",
    "kvm",
    "bochs",
    "vmware",
    "virtualbox",
    "innotek",
    "xen",
    "parallels",
    "amazon ec2",
    "google compute engine",
    "digitalocean",
    "hetzner",
    "linode",
    "vultr",
    "scaleway",
    "openstack",
    "cloud",
    "virtual machine",
];

fn apple(product: &str) -> Option<&'static str> {
    let name: String = product
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if name.starts_with("macmini") {
        Some("mac-mini")
    } else if name.starts_with("macstudio") {
        Some("mac-studio")
    } else if name.starts_with("macbook") {
        Some("laptop")
    } else if name.starts_with("imac") || name.starts_with("macpro") {
        Some("desktop")
    } else {
        None
    }
}

/// From the SMBIOS chassis type, vendor and product a Linux kernel reports.
fn from_dmi(chassis: Option<&str>, vendor: &str, product: &str) -> Option<&'static str> {
    let named = format!("{vendor} {product}").to_lowercase();
    if VIRTUALIZATION_MARKERS
        .iter()
        .any(|marker| named.contains(marker))
    {
        return Some("cloud");
    }
    if let Some(kind) = apple(product) {
        return Some(kind);
    }
    match chassis? {
        "3" | "4" | "5" | "6" | "7" | "13" | "15" | "16" | "35" => Some("desktop"),
        "8" | "9" | "10" | "14" | "31" | "32" => Some("laptop"),
        "17" | "18" | "19" | "20" | "21" | "22" | "23" | "24" | "28" => Some("server"),
        _ => None,
    }
}

fn output(program: &str, arguments: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn darwin() -> Option<&'static str> {
    let product = output("ioreg", &["-rd1", "-n", "product"]).and_then(|text| {
        let line = text.split("\"product-name\"").nth(1)?;
        let value = line.split("<\"").nth(1)?;
        value.split("\">").next().map(String::from)
    });
    product
        .as_deref()
        .and_then(apple)
        .or_else(|| apple(&output("sysctl", &["-n", "hw.model"])?))
}

fn linux() -> Option<&'static str> {
    let read = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    };
    // WSL 2 presents itself as a virtual machine, so it is asked first.
    if read("/proc/sys/kernel/osrelease")
        .is_some_and(|release| release.to_lowercase().contains("microsoft"))
    {
        return Some("linux");
    }
    let dmi = |name: &str| read(&format!("/sys/class/dmi/id/{name}"));
    from_dmi(
        dmi("chassis_type").as_deref(),
        &dmi("sys_vendor").unwrap_or_default(),
        &dmi("product_name").unwrap_or_default(),
    )
}

/// `OCEAN_ENVIRONMENT_MACHINE_KIND` overrides what is found.
pub(crate) fn kind() -> Option<&'static str> {
    static KIND: LazyLock<Option<&'static str>> = LazyLock::new(|| {
        let chosen = std::env::var("OCEAN_ENVIRONMENT_MACHINE_KIND").ok();
        if let Some(kind) = chosen.and_then(|chosen| KINDS.iter().find(|kind| **kind == chosen)) {
            return Some(kind);
        }
        if cfg!(target_os = "macos") {
            darwin()
        } else if cfg!(target_os = "linux") {
            linux()
        } else {
            None
        }
    });
    *KIND
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_machines_kind() {
        assert_eq!(from_dmi(Some("10"), "Lenovo", "ThinkPad"), Some("laptop"));
        assert_eq!(from_dmi(Some("3"), "QEMU", "Standard PC"), Some("cloud"));
        assert_eq!(from_dmi(None, "Apple", "MacBook Pro"), Some("laptop"));
        assert_eq!(from_dmi(None, "Acme", "Box"), None);
    }
}
