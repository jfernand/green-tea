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
}
