use green_tea_acpi::dmar::{DmarScopeOwner, DmarTable, PciFunctionInfo, PciRequesterId};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const DEFAULT_DMAR: &str = "/sys/firmware/acpi/tables/DMAR";
const PCI_DEVICES: &str = "/sys/bus/pci/devices";

struct Device {
    info: PciFunctionInfo,
    vendor: u16,
    product: u16,
    group: Option<String>,
    group_type: Option<String>,
    driver: Option<String>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("dmar-inventory: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let dmar_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_DMAR.to_owned());
    let dmar_bytes = fs::read(&dmar_path).map_err(|error| format!("{dmar_path}: {error}"))?;
    let dmar =
        DmarTable::parse(&dmar_bytes).map_err(|error| format!("invalid DMAR table: {error:?}"))?;
    let devices = read_devices(Path::new(PCI_DEVICES))?;

    println!(
        "DMAR: HAW={} flags={:#04x} remapping-units={} RMRRs={} scopes={}",
        dmar.host_address_width(),
        dmar.flags(),
        dmar.remapping_units()
            .len(),
        dmar.reserved_regions()
            .len(),
        dmar.scopes()
            .count()
    );
    for (index, unit) in dmar
        .remapping_units()
        .iter()
        .enumerate()
    {
        println!(
            "DRHD {index}: segment={:04x} register={:#x} include-all={}",
            unit.segment, unit.register_base, unit.include_all
        );
        for scope in dmar
            .scopes()
            .filter(|scope| scope.owner == DmarScopeOwner::RemappingUnit(index as u8))
        {
            println!("  scope: {scope:?}");
        }
    }
    for (index, region) in dmar
        .reserved_regions()
        .iter()
        .enumerate()
    {
        println!(
            "RMRR {index}: segment={:04x} range={:#x}..{:#x}",
            region.segment, region.start, region.end
        );
        for scope in dmar
            .scopes()
            .filter(|scope| scope.owner == DmarScopeOwner::ReservedRegion(index as u8))
        {
            println!("  scope: {scope:?}");
        }
    }

    println!("PCI functions from {PCI_DEVICES} (read-only):");
    let topology = topology(&devices);
    for device in &devices {
        let requester = device
            .info
            .requester;
        let route = dmar.resolve_remapping_unit(requester, &topology);
        let rmrrs = dmar
            .reserved_regions()
            .iter()
            .enumerate()
            .filter_map(|(index, _)| {
                match dmar.requester_in_reserved_region(index, requester, &topology) {
                    Ok(true) => Some(Ok(index)),
                    Ok(false) => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .collect::<Result<Vec<_>, _>>();
        println!(
            "  {:04x}:{:02x}:{:02x}.{} {:04x}:{:04x} {:?} route={route:?} RMRR={rmrrs:?} group={} domain={} driver={}",
            requester.segment,
            requester.bus,
            requester.device,
            requester.function,
            device.vendor,
            device.product,
            device
                .info
                .header_type,
            device
                .group
                .as_deref()
                .unwrap_or("-"),
            device
                .group_type
                .as_deref()
                .unwrap_or("-"),
            device
                .driver
                .as_deref()
                .unwrap_or("-")
        );
    }
    println!(
        "This is firmware routing and Linux topology inventory only; it proves no DMA isolation or safe device takeover."
    );
    Ok(())
}

fn topology(devices: &[Device]) -> Vec<PciFunctionInfo> {
    devices
        .iter()
        .map(|device| device.info)
        .collect()
}

fn read_devices(root: &Path) -> Result<Vec<Device>, String> {
    let entries = fs::read_dir(root).map_err(|error| format!("{}: {error}", root.display()))?;
    let mut devices = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", root.display()))?;
        let path = entry.path();
        let name = entry
            .file_name()
            .to_string_lossy()
            .into_owned();
        let requester =
            parse_requester(&name).ok_or_else(|| format!("invalid PCI sysfs name: {name}"))?;
        let mut config = [0u8; 64];
        File::open(path.join("config"))
            .and_then(|mut file| file.read_exact(&mut config))
            .map_err(|error| format!("{name} config: {error}"))?;
        let vendor = u16::from_le_bytes([config[0], config[1]]);
        if vendor == u16::MAX {
            continue;
        }
        let product = u16::from_le_bytes([config[2], config[3]]);
        let header_type = config[0x0e] & 0x7f;
        let info = match header_type {
            0 => PciFunctionInfo::endpoint(requester),
            1 => PciFunctionInfo::bridge(requester, config[0x18], config[0x19], config[0x1a]),
            other => PciFunctionInfo::other(requester, other),
        };
        let group = symlink_name(&path.join("iommu_group"));
        let group_type = fs::read_to_string(path.join("iommu_group/type"))
            .ok()
            .map(|value| {
                value
                    .trim()
                    .to_owned()
            });
        let driver = symlink_name(&path.join("driver"));
        devices.push(Device {
            info,
            vendor,
            product,
            group,
            group_type,
            driver,
        });
    }
    devices.sort_by_key(|device| {
        let requester = device
            .info
            .requester;
        (
            requester.segment,
            requester.bus,
            requester.device,
            requester.function,
        )
    });
    Ok(devices)
}

fn symlink_name(path: &Path) -> Option<String> {
    fs::read_link(path)
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| {
                    name.to_string_lossy()
                        .into_owned()
                })
        })
}

fn parse_requester(name: &str) -> Option<PciRequesterId> {
    let (segment, rest) = name.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (device, function) = rest.split_once('.')?;
    Some(PciRequesterId {
        segment: u16::from_str_radix(segment, 16).ok()?,
        bus: u8::from_str_radix(bus, 16).ok()?,
        device: u8::from_str_radix(device, 16).ok()?,
        function: function
            .parse()
            .ok()?,
    })
}
