//! Bounded parsing of the ACPI DMA-remapping table.

use super::{HEADER, MAX_TABLE, sum, u32_at, u64_at};

const DMAR_HEADER: usize = HEADER + 12;
const PAGE_SIZE: u64 = 4096;

pub const MAX_DRHD: usize = 16;
pub const MAX_RMRR: usize = 16;
pub const MAX_DEVICE_SCOPES: usize = 64;
pub const MAX_SCOPE_PATH: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmarError {
    InvalidTable,
    InvalidChecksum,
    InvalidLength,
    InvalidStructure,
    InvalidReserved,
    InvalidRange,
    InvalidScope,
    UnsupportedStructure,
    UnsupportedScope,
    Capacity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciPath {
    pub device: u8,
    pub function: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmarScopeType {
    Endpoint,
    Bridge,
    IoApic,
    Hpet,
    NamespaceDevice,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmarScopeOwner {
    RemappingUnit(u8),
    ReservedRegion(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciRequesterId {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciRequesterId {
    const fn is_valid(self) -> bool {
        self.device < 32 && self.function < 8
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciHeaderType {
    Endpoint,
    Bridge,
    Other(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciFunctionInfo {
    pub requester: PciRequesterId,
    pub header_type: PciHeaderType,
    pub primary_bus: u8,
    pub secondary_bus: u8,
    pub subordinate_bus: u8,
}

impl PciFunctionInfo {
    pub const fn endpoint(requester: PciRequesterId) -> Self {
        Self {
            requester,
            header_type: PciHeaderType::Endpoint,
            primary_bus: 0,
            secondary_bus: 0,
            subordinate_bus: 0,
        }
    }

    pub const fn bridge(
        requester: PciRequesterId,
        primary_bus: u8,
        secondary_bus: u8,
        subordinate_bus: u8,
    ) -> Self {
        Self {
            requester,
            header_type: PciHeaderType::Bridge,
            primary_bus,
            secondary_bus,
            subordinate_bus,
        }
    }

    pub const fn other(requester: PciRequesterId, header_type: u8) -> Self {
        Self {
            requester,
            header_type: PciHeaderType::Other(header_type),
            primary_bus: 0,
            secondary_bus: 0,
            subordinate_bus: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmarResolveError {
    InvalidRequester,
    InvalidScopePath,
    RequesterNotFound,
    ScopeFunctionNotFound,
    InvalidBridge,
    IncompleteBridgeTopology,
    AmbiguousTopology,
    UnsupportedPciHeader,
    InvalidReservedRegion,
    NoRemappingUnit,
    AmbiguousRemappingUnit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmarDeviceScope {
    pub owner: DmarScopeOwner,
    pub kind: DmarScopeType,
    pub enumeration_id: u8,
    pub start_bus: u8,
    pub path: [PciPath; MAX_SCOPE_PATH],
    pub path_len: u8,
}

impl DmarDeviceScope {
    const EMPTY_PATH: [PciPath; MAX_SCOPE_PATH] = [PciPath {
        device: 0,
        function: 0,
    }; MAX_SCOPE_PATH];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmarUnit {
    pub segment: u16,
    pub register_base: u64,
    pub include_all: bool,
    pub first_scope: usize,
    pub scope_count: usize,
}

impl DmarUnit {
    const EMPTY: Self = Self {
        segment: 0,
        register_base: 0,
        include_all: false,
        first_scope: 0,
        scope_count: 0,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmarReservedRegion {
    pub segment: u16,
    pub start: u64,
    /// Exclusive end of the reserved physical range.
    pub end: u64,
    pub first_scope: usize,
    pub scope_count: usize,
}

impl DmarReservedRegion {
    const EMPTY: Self = Self {
        segment: 0,
        start: 0,
        end: 0,
        first_scope: 0,
        scope_count: 0,
    };
}

/// A checked, fixed-capacity view of the DMAR structures needed for device assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmarTable {
    host_address_width: u8,
    flags: u8,
    units: [DmarUnit; MAX_DRHD],
    unit_count: usize,
    reserved_regions: [DmarReservedRegion; MAX_RMRR],
    reserved_count: usize,
    scopes: [Option<DmarDeviceScope>; MAX_DEVICE_SCOPES],
    scope_count: usize,
}

impl DmarTable {
    /// Parse one checksum-verified ACPI DMAR table. Unsupported structure kinds are rejected,
    /// not skipped, so callers cannot mistake partial discovery for complete topology.
    pub fn parse(bytes: &[u8]) -> Result<Self, DmarError> {
        if bytes.get(..4) != Some(b"DMAR") {
            return Err(DmarError::InvalidTable);
        }
        if bytes.len() < DMAR_HEADER || bytes.len() > MAX_TABLE {
            return Err(DmarError::InvalidLength);
        }
        let declared_len = u32_at(bytes, 4).ok_or(DmarError::InvalidLength)? as usize;
        if declared_len != bytes.len() {
            return Err(DmarError::InvalidLength);
        }
        if sum(bytes) != 0 {
            return Err(DmarError::InvalidChecksum);
        }

        let raw_width = bytes[HEADER];
        let host_address_width = raw_width
            .checked_add(1)
            .ok_or(DmarError::InvalidTable)?;
        let flags = bytes[HEADER + 1];
        if host_address_width == 0 || host_address_width > 64 || flags & !0x07 != 0 {
            return Err(DmarError::InvalidTable);
        }
        if bytes[HEADER + 2..DMAR_HEADER]
            .iter()
            .any(|byte| *byte != 0)
        {
            return Err(DmarError::InvalidReserved);
        }

        let mut table = Self {
            host_address_width,
            flags,
            units: [DmarUnit::EMPTY; MAX_DRHD],
            unit_count: 0,
            reserved_regions: [DmarReservedRegion::EMPTY; MAX_RMRR],
            reserved_count: 0,
            scopes: [None; MAX_DEVICE_SCOPES],
            scope_count: 0,
        };

        let mut at = DMAR_HEADER;
        while at < bytes.len() {
            if bytes.len() - at < 4 {
                return Err(DmarError::InvalidLength);
            }
            let kind = u16_at(bytes, at).ok_or(DmarError::InvalidLength)?;
            let length = usize::from(u16_at(bytes, at + 2).ok_or(DmarError::InvalidLength)?);
            if length < 4 {
                return Err(DmarError::InvalidStructure);
            }
            let end = at
                .checked_add(length)
                .ok_or(DmarError::InvalidLength)?;
            if end > bytes.len() {
                return Err(DmarError::InvalidLength);
            }
            match kind {
                0 => table.parse_drhd(bytes, at, end)?,
                1 => table.parse_rmrr(bytes, at, end)?,
                _ => return Err(DmarError::UnsupportedStructure),
            }
            at = end;
        }

        Ok(table)
    }

    pub const fn host_address_width(&self) -> u8 {
        self.host_address_width
    }

    pub const fn flags(&self) -> u8 {
        self.flags
    }

    pub fn remapping_units(&self) -> &[DmarUnit] {
        &self.units[..self.unit_count]
    }

    pub fn reserved_regions(&self) -> &[DmarReservedRegion] {
        &self.reserved_regions[..self.reserved_count]
    }

    pub fn scopes(&self) -> impl Iterator<Item = &DmarDeviceScope> {
        self.scopes[..self.scope_count]
            .iter()
            .map(|scope| {
                scope
                    .as_ref()
                    .expect("scope count is valid")
            })
    }

    /// Resolve a requester to one explicit DRHD, or to the unique include-all DRHD only if no
    /// explicit unit covers it. This reports firmware routing, not DMA authorization or proof of
    /// isolation-group ownership.
    pub fn resolve_remapping_unit(
        &self,
        requester: PciRequesterId,
        topology: &[PciFunctionInfo],
    ) -> Result<usize, DmarResolveError> {
        if !requester.is_valid() {
            return Err(DmarResolveError::InvalidRequester);
        }
        find_function(topology, requester, DmarResolveError::RequesterNotFound)?;

        let mut explicit_match = None;
        for (index, unit) in self.remapping_units().iter().enumerate() {
            if unit.segment != requester.segment || unit.include_all {
                continue;
            }
            let end = unit.first_scope + unit.scope_count;
            let mut matches = false;
            for scope in self.scopes[unit.first_scope..end].iter().flatten() {
                if scope_matches(scope, unit.segment, requester, topology)? {
                    matches = true;
                    break;
                }
            }
            if matches {
                if explicit_match.replace(index).is_some() {
                    return Err(DmarResolveError::AmbiguousRemappingUnit);
                }
            }
        }
        if let Some(index) = explicit_match {
            return Ok(index);
        }

        let mut include_all = None;
        for (index, unit) in self.remapping_units().iter().enumerate() {
            if unit.segment == requester.segment && unit.include_all {
                if include_all.replace(index).is_some() {
                    return Err(DmarResolveError::AmbiguousRemappingUnit);
                }
            }
        }
        include_all.ok_or(DmarResolveError::NoRemappingUnit)
    }

    /// Whether this PCI requester belongs to the firmware-reserved memory region at `index`.
    /// The caller must separately honor the region's memory ownership and platform semantics.
    pub fn requester_in_reserved_region(
        &self,
        index: usize,
        requester: PciRequesterId,
        topology: &[PciFunctionInfo],
    ) -> Result<bool, DmarResolveError> {
        if !requester.is_valid() {
            return Err(DmarResolveError::InvalidRequester);
        }
        let region = self
            .reserved_regions()
            .get(index)
            .ok_or(DmarResolveError::InvalidReservedRegion)?;
        if region.segment != requester.segment {
            return Ok(false);
        }
        find_function(topology, requester, DmarResolveError::RequesterNotFound)?;

        let end = region.first_scope + region.scope_count;
        for scope in self.scopes[region.first_scope..end].iter().flatten() {
            if scope_matches(scope, region.segment, requester, topology)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn parse_drhd(&mut self, bytes: &[u8], at: usize, end: usize) -> Result<(), DmarError> {
        if end - at < 16 {
            return Err(DmarError::InvalidStructure);
        }
        let flags = bytes[at + 4];
        if flags & !1 != 0 || bytes[at + 5] != 0 {
            return Err(DmarError::InvalidReserved);
        }
        let segment = u16_at(bytes, at + 6).ok_or(DmarError::InvalidStructure)?;
        let register_base = u64_at(bytes, at + 8).ok_or(DmarError::InvalidStructure)?;
        if register_base == 0
            || !register_base.is_multiple_of(PAGE_SIZE)
            || (self.host_address_width < 64 && register_base >> self.host_address_width != 0)
        {
            return Err(DmarError::InvalidRange);
        }
        if self.unit_count == MAX_DRHD {
            return Err(DmarError::Capacity);
        }
        let unit_index = self.unit_count;
        let first_scope = self.scope_count;
        self.parse_scopes(
            bytes,
            at + 16,
            end,
            DmarScopeOwner::RemappingUnit(unit_index as u8),
        )?;
        self.units[unit_index] = DmarUnit {
            segment,
            register_base,
            include_all: flags & 1 != 0,
            first_scope,
            scope_count: self.scope_count - first_scope,
        };
        self.unit_count += 1;
        Ok(())
    }

    fn parse_rmrr(&mut self, bytes: &[u8], at: usize, end: usize) -> Result<(), DmarError> {
        if end - at < 24 {
            return Err(DmarError::InvalidStructure);
        }
        if bytes[at + 4..at + 6]
            .iter()
            .any(|byte| *byte != 0)
        {
            return Err(DmarError::InvalidReserved);
        }
        let segment = u16_at(bytes, at + 6).ok_or(DmarError::InvalidStructure)?;
        let start = u64_at(bytes, at + 8).ok_or(DmarError::InvalidStructure)?;
        let limit = u64_at(bytes, at + 16).ok_or(DmarError::InvalidStructure)?;
        let end_exclusive = limit
            .checked_add(1)
            .ok_or(DmarError::InvalidRange)?;
        if start > limit
            || !start.is_multiple_of(PAGE_SIZE)
            || !end_exclusive.is_multiple_of(PAGE_SIZE)
            || (self.host_address_width < 64 && end_exclusive > (1u64 << self.host_address_width))
        {
            return Err(DmarError::InvalidRange);
        }
        if self.reserved_count == MAX_RMRR {
            return Err(DmarError::Capacity);
        }
        let region_index = self.reserved_count;
        let first_scope = self.scope_count;
        self.parse_scopes(
            bytes,
            at + 24,
            end,
            DmarScopeOwner::ReservedRegion(region_index as u8),
        )?;
        self.reserved_regions[region_index] = DmarReservedRegion {
            segment,
            start,
            end: end_exclusive,
            first_scope,
            scope_count: self.scope_count - first_scope,
        };
        self.reserved_count += 1;
        Ok(())
    }

    fn parse_scopes(
        &mut self,
        bytes: &[u8],
        mut at: usize,
        end: usize,
        owner: DmarScopeOwner,
    ) -> Result<(), DmarError> {
        while at < end {
            if end - at < 6 {
                return Err(DmarError::InvalidScope);
            }
            let length = usize::from(bytes[at + 1]);
            if length < 8
                || length % 2 != 0
                || at
                    .checked_add(length)
                    .is_none_or(|next| next > end)
            {
                return Err(DmarError::InvalidScope);
            }
            if bytes[at + 2] != 0 || bytes[at + 3] != 0 {
                return Err(DmarError::InvalidReserved);
            }
            let kind = match bytes[at] {
                1 => DmarScopeType::Endpoint,
                2 => DmarScopeType::Bridge,
                3 => DmarScopeType::IoApic,
                4 => DmarScopeType::Hpet,
                5 => DmarScopeType::NamespaceDevice,
                _ => return Err(DmarError::UnsupportedScope),
            };
            let path_count = (length - 6) / 2;
            if path_count > MAX_SCOPE_PATH {
                return Err(DmarError::Capacity);
            }
            let mut path = DmarDeviceScope::EMPTY_PATH;
            for (index, pair) in bytes[at + 6..at + length]
                .chunks_exact(2)
                .enumerate()
            {
                if pair[0] >= 32 || pair[1] >= 8 {
                    return Err(DmarError::InvalidScope);
                }
                path[index] = PciPath {
                    device: pair[0],
                    function: pair[1],
                };
            }
            if self.scope_count == MAX_DEVICE_SCOPES {
                return Err(DmarError::Capacity);
            }
            self.scopes[self.scope_count] = Some(DmarDeviceScope {
                owner,
                kind,
                enumeration_id: bytes[at + 4],
                start_bus: bytes[at + 5],
                path,
                path_len: path_count as u8,
            });
            self.scope_count += 1;
            at += length;
        }
        Ok(())
    }
}

fn find_function(
    topology: &[PciFunctionInfo],
    requester: PciRequesterId,
    missing: DmarResolveError,
) -> Result<PciFunctionInfo, DmarResolveError> {
    let mut found = None;
    for function in topology
        .iter()
        .filter(|function| function.requester == requester)
    {
        if found.replace(*function).is_some() {
            return Err(DmarResolveError::AmbiguousTopology);
        }
    }
    found.ok_or(missing)
}

fn validate_bridge(function: PciFunctionInfo) -> Result<(), DmarResolveError> {
    if function.header_type != PciHeaderType::Bridge
        || function.primary_bus != function.requester.bus
        || function.secondary_bus == 0
        || function.secondary_bus == function.primary_bus
        || function.secondary_bus > function.subordinate_bus
    {
        return Err(DmarResolveError::InvalidBridge);
    }
    Ok(())
}

fn scope_matches(
    scope: &DmarDeviceScope,
    segment: u16,
    requester: PciRequesterId,
    topology: &[PciFunctionInfo],
) -> Result<bool, DmarResolveError> {
    if segment != requester.segment
        || !matches!(scope.kind, DmarScopeType::Endpoint | DmarScopeType::Bridge)
    {
        return Ok(false);
    }
    let path_len = usize::from(scope.path_len);
    if path_len == 0 || path_len > MAX_SCOPE_PATH {
        return Err(DmarResolveError::InvalidScopePath);
    }

    let mut bus = scope.start_bus;
    let mut parent_range = None;
    let mut final_bridge = None;
    let mut final_endpoint = None;
    for (index, path) in scope.path[..path_len].iter().enumerate() {
        if path.device >= 32 || path.function >= 8 {
            return Err(DmarResolveError::InvalidScopePath);
        }
        let bdf = PciRequesterId {
            segment,
            bus,
            device: path.device,
            function: path.function,
        };
        let function = find_function(topology, bdf, DmarResolveError::ScopeFunctionNotFound)?;
        let is_last = index + 1 == path_len;
        let is_bridge_scope = scope.kind == DmarScopeType::Bridge;
        if is_last && !is_bridge_scope {
            if function.header_type != PciHeaderType::Endpoint {
                return Err(DmarResolveError::UnsupportedPciHeader);
            }
            final_endpoint = Some(bdf);
        } else {
            validate_bridge(function)?;
            if let Some((parent_start, parent_end)) = parent_range
                && (bus < parent_start
                    || bus > parent_end
                    || function.secondary_bus < parent_start
                    || function.subordinate_bus > parent_end)
            {
                return Err(DmarResolveError::InvalidBridge);
            }
            parent_range = Some((function.secondary_bus, function.subordinate_bus));
            if is_last {
                final_bridge = Some(function);
            } else {
                bus = function.secondary_bus;
            }
        }
    }

    if let Some(endpoint) = final_endpoint {
        return Ok(endpoint == requester);
    }
    let bridge = final_bridge.ok_or(DmarResolveError::InvalidScopePath)?;
    if bridge.requester == requester {
        return Ok(true);
    }
    if requester.bus < bridge.secondary_bus || requester.bus > bridge.subordinate_bus {
        return Ok(false);
    }
    bus_descends_from(
        requester.segment,
        requester.bus,
        bridge.secondary_bus,
        bridge.subordinate_bus,
        topology,
    )
}

fn bus_descends_from(
    segment: u16,
    mut bus: u8,
    ancestor: u8,
    ancestor_subordinate: u8,
    topology: &[PciFunctionInfo],
) -> Result<bool, DmarResolveError> {
    for _ in 0..=u8::MAX {
        if bus == ancestor {
            return Ok(true);
        }
        let mut parent = None;
        for function in topology.iter().copied().filter(|function| {
            function.requester.segment == segment
                && function.header_type == PciHeaderType::Bridge
                && function.secondary_bus == bus
        }) {
            validate_bridge(function)?;
            if parent.replace(function).is_some() {
                return Err(DmarResolveError::AmbiguousTopology);
            }
        }
        let bridge = parent.ok_or(DmarResolveError::IncompleteBridgeTopology)?;
        if bridge.secondary_bus < ancestor
            || bridge.subordinate_bus > ancestor_subordinate
        {
            return Err(DmarResolveError::InvalidBridge);
        }
        bus = bridge.primary_bus;
    }
    Err(DmarResolveError::IncompleteBridgeTopology)
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes
            .get(at..at + 2)?
            .try_into()
            .ok()?,
    ))
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn table(structures: &[u8]) -> Vec<u8> {
        let mut body = std::vec![0u8; 12];
        body[0] = 47;
        body[1] = 5;
        body.extend(structures);
        let mut bytes = std::vec![0u8; HEADER];
        bytes[..4].copy_from_slice(b"DMAR");
        bytes.extend(body);
        let length = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        bytes[9] = 0u8.wrapping_sub(sum(&bytes));
        bytes
    }

    fn scope(kind: u8, bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
        let mut bytes = std::vec![kind, (6 + 2 * path.len()) as u8, 0, 0, 0, bus];
        for &(device, function) in path {
            bytes.extend([device, function]);
        }
        bytes
    }

    fn drhd(flags: u8, segment: u16, register_base: u64, scopes: &[u8]) -> Vec<u8> {
        let mut bytes = std::vec![0, 0, 0, 0, flags, 0];
        bytes.extend(segment.to_le_bytes());
        bytes.extend(register_base.to_le_bytes());
        bytes.extend(scopes);
        let length = bytes.len() as u16;
        bytes[2..4].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    fn rmrr(segment: u16, start: u64, limit: u64, scopes: &[u8]) -> Vec<u8> {
        let mut bytes = std::vec![1, 0, 0, 0, 0, 0];
        bytes.extend(segment.to_le_bytes());
        bytes.extend(start.to_le_bytes());
        bytes.extend(limit.to_le_bytes());
        bytes.extend(scopes);
        let length = bytes.len() as u16;
        bytes[2..4].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    #[test]
    fn enumerates_units_reserved_memory_and_scopes() {
        let unit_scope = scope(3, 0, &[(31, 0)]);
        let reserved_scope = scope(1, 0, &[(4, 2)]);
        let mut structures = drhd(1, 0, 0xfed9_1000, &unit_scope);
        structures.extend(rmrr(0, 0x7000_0000, 0x747f_ffff, &reserved_scope));
        let parsed = DmarTable::parse(&table(&structures)).unwrap();

        assert_eq!(parsed.host_address_width(), 48);
        assert_eq!(parsed.flags(), 5);
        assert_eq!(
            parsed
                .remapping_units()
                .len(),
            1
        );
        assert_eq!(parsed.remapping_units()[0].register_base, 0xfed9_1000);
        assert!(parsed.remapping_units()[0].include_all);
        assert_eq!(parsed.reserved_regions()[0].start, 0x7000_0000);
        assert_eq!(parsed.reserved_regions()[0].end, 0x7480_0000);
        let scopes: std::vec::Vec<_> = parsed
            .scopes()
            .copied()
            .collect();
        assert_eq!(scopes.len(), 2);
        assert_eq!(scopes[0].owner, DmarScopeOwner::RemappingUnit(0));
        assert_eq!(scopes[0].kind, DmarScopeType::IoApic);
        assert_eq!(
            scopes[0].path[0],
            PciPath {
                device: 31,
                function: 0
            }
        );
        assert_eq!(scopes[1].owner, DmarScopeOwner::ReservedRegion(0));
    }

    #[test]
    fn rejects_bad_checksum_lengths_reserved_bytes_and_unknown_structures() {
        let valid = table(&drhd(1, 0, 0xfed9_0000, &[]));
        let mut bad_checksum = valid.clone();
        bad_checksum[9] ^= 1;
        assert_eq!(
            DmarTable::parse(&bad_checksum),
            Err(DmarError::InvalidChecksum)
        );

        let mut truncated = valid.clone();
        truncated.truncate(truncated.len() - 1);
        assert_eq!(DmarTable::parse(&truncated), Err(DmarError::InvalidLength));

        let mut reserved = drhd(1, 0, 0xfed9_0000, &[]);
        reserved[5] = 1;
        assert_eq!(
            DmarTable::parse(&table(&reserved)),
            Err(DmarError::InvalidReserved)
        );

        let unsupported = [9, 0, 4, 0];
        assert_eq!(
            DmarTable::parse(&table(&unsupported)),
            Err(DmarError::UnsupportedStructure)
        );
    }

    #[test]
    fn rejects_invalid_scope_paths_and_rmrr_geometry() {
        let mut invalid_device = drhd(0, 0, 0xfed9_0000, &scope(1, 0, &[(32, 0)]));
        // Keep a valid descriptor length while replacing its device number.
        invalid_device[22] = 32;
        assert_eq!(
            DmarTable::parse(&table(&invalid_device)),
            Err(DmarError::InvalidScope)
        );

        let unaligned = rmrr(0, 0x7000_0001, 0x7000_0fff, &[]);
        assert_eq!(
            DmarTable::parse(&table(&unaligned)),
            Err(DmarError::InvalidRange)
        );

        let malformed_scope = drhd(0, 0, 0xfed9_0000, &[1, 7, 0, 0, 0, 0, 1]);
        assert_eq!(
            DmarTable::parse(&table(&malformed_scope)),
            Err(DmarError::InvalidScope)
        );
    }

    fn requester(segment: u16, bus: u8, device: u8, function: u8) -> PciRequesterId {
        PciRequesterId {
            segment,
            bus,
            device,
            function,
        }
    }

    #[test]
    fn resolves_nested_bridge_scope_before_include_all_and_reports_rmrr_membership() {
        let gpu_scope = scope(1, 0, &[(1, 0), (2, 0), (0, 0)]);
        let bridge_rmrr_scope = scope(2, 0, &[(1, 0)]);
        let mut structures = drhd(0, 0, 0xfed9_0000, &gpu_scope);
        structures.extend(drhd(1, 0, 0xfed9_1000, &[]));
        structures.extend(rmrr(0, 0x7000_0000, 0x7000_0fff, &bridge_rmrr_scope));
        let dmar = DmarTable::parse(&table(&structures)).unwrap();
        let gpu = requester(0, 2, 0, 0);
        let other = requester(0, 7, 0, 0);
        let topology = [
            PciFunctionInfo::bridge(requester(0, 0, 1, 0), 0, 1, 4),
            PciFunctionInfo::bridge(requester(0, 1, 2, 0), 1, 2, 3),
            PciFunctionInfo::endpoint(gpu),
            PciFunctionInfo::endpoint(other),
        ];

        assert_eq!(dmar.resolve_remapping_unit(gpu, &topology), Ok(0));
        assert_eq!(dmar.resolve_remapping_unit(other, &topology), Ok(1));
        assert_eq!(dmar.requester_in_reserved_region(0, gpu, &topology), Ok(true));
        assert_eq!(dmar.requester_in_reserved_region(0, other, &topology), Ok(false));
    }

    #[test]
    fn rejects_ambiguous_explicit_and_include_all_routing() {
        let path = scope(1, 0, &[(4, 0)]);
        let mut structures = drhd(0, 0, 0xfed9_0000, &path);
        structures.extend(drhd(0, 0, 0xfed9_1000, &path));
        let dmar = DmarTable::parse(&table(&structures)).unwrap();
        let device = requester(0, 0, 4, 0);
        let topology = [PciFunctionInfo::endpoint(device)];
        assert_eq!(
            dmar.resolve_remapping_unit(device, &topology),
            Err(DmarResolveError::AmbiguousRemappingUnit)
        );

        let mut structures = drhd(1, 0, 0xfed9_0000, &[]);
        structures.extend(drhd(1, 0, 0xfed9_1000, &[]));
        let dmar = DmarTable::parse(&table(&structures)).unwrap();
        assert_eq!(
            dmar.resolve_remapping_unit(device, &topology),
            Err(DmarResolveError::AmbiguousRemappingUnit)
        );
    }

    #[test]
    fn rejects_missing_or_malformed_bridge_topology() {
        let path = scope(1, 0, &[(1, 0), (2, 0), (0, 0)]);
        let dmar = DmarTable::parse(&table(&drhd(0, 0, 0xfed9_0000, &path))).unwrap();
        let gpu = requester(0, 2, 0, 0);
        let no_parent = [
            PciFunctionInfo::bridge(requester(0, 0, 1, 0), 0, 1, 4),
            PciFunctionInfo::endpoint(gpu),
        ];
        assert_eq!(
            dmar.resolve_remapping_unit(gpu, &no_parent),
            Err(DmarResolveError::ScopeFunctionNotFound)
        );

        let bad_bridge = [
            PciFunctionInfo::bridge(requester(0, 0, 1, 0), 1, 1, 4),
            PciFunctionInfo::bridge(requester(0, 1, 2, 0), 1, 2, 3),
            PciFunctionInfo::endpoint(gpu),
        ];
        assert_eq!(
            dmar.resolve_remapping_unit(gpu, &bad_bridge),
            Err(DmarResolveError::InvalidBridge)
        );

        let out_of_range_child = [
            PciFunctionInfo::bridge(requester(0, 0, 1, 0), 0, 1, 4),
            PciFunctionInfo::bridge(requester(0, 1, 2, 0), 1, 2, 5),
            PciFunctionInfo::endpoint(gpu),
        ];
        assert_eq!(
            dmar.resolve_remapping_unit(gpu, &out_of_range_child),
            Err(DmarResolveError::InvalidBridge)
        );

        let bridge_scope = scope(2, 0, &[(1, 0)]);
        let dmar = DmarTable::parse(&table(&drhd(0, 0, 0xfed9_0000, &bridge_scope))).unwrap();
        let missing_child_bridge = [
            PciFunctionInfo::bridge(requester(0, 0, 1, 0), 0, 1, 4),
            PciFunctionInfo::endpoint(gpu),
        ];
        assert_eq!(
            dmar.resolve_remapping_unit(gpu, &missing_child_bridge),
            Err(DmarResolveError::IncompleteBridgeTopology)
        );
    }

    #[test]
    fn requester_resolution_respects_segment_boundaries_and_validates_ids() {
        let path = scope(1, 0, &[(4, 0)]);
        let mut structures = drhd(0, 0, 0xfed9_0000, &path);
        structures.extend(rmrr(0, 0x7000_0000, 0x7000_0fff, &path));
        let dmar = DmarTable::parse(&table(&structures)).unwrap();
        let device = requester(1, 0, 4, 0);
        let topology = [PciFunctionInfo::endpoint(device)];
        assert_eq!(
            dmar.resolve_remapping_unit(device, &topology),
            Err(DmarResolveError::NoRemappingUnit)
        );
        assert_eq!(
            dmar.requester_in_reserved_region(0, device, &topology),
            Ok(false)
        );

        let invalid = requester(0, 0, 32, 0);
        assert_eq!(
            dmar.resolve_remapping_unit(invalid, &[]),
            Err(DmarResolveError::InvalidRequester)
        );
    }
}
