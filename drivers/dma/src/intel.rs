//! Intel VT-d capability decoding shared by hardware backends and host tests.

use crate::{DmaError, DmaPermissions, PAGE_SIZE};

const VERSION_MAJOR_MASK: u8 = 0xf0;
const CAP_FAULT_OFFSET_SHIFT: u32 = 24;
const CAP_FAULT_COUNT_SHIFT: u32 = 40;
const CAP_MGAW_SHIFT: u32 = 16;
const CAP_SAGAW_SHIFT: u32 = 8;
const ECAP_IOTLB_OFFSET_SHIFT: u32 = 8;

/// A qualified subset of an Intel remapping unit's architectural capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Capabilities {
    pub version: u8,
    /// Physical-address width reported by the remapping unit.
    pub physical_address_width: u8,
    /// First supported second-level IOVA width suitable for 4 KiB pages.
    pub iova_width: u8,
    /// Context-entry AW encoding corresponding to `iova_width`.
    pub address_width_encoding: u8,
    pub coherent_page_walks: bool,
    pub caching_mode: bool,
    pub fault_register_offset: usize,
    pub fault_register_count: usize,
    pub iotlb_register_offset: usize,
    pub register_bytes: usize,
}

impl Capabilities {
    /// Decode version, CAP and ECAP registers. The first implementation supports 39- and
    /// 48-bit second-level tables, 4 KiB pages, and the register-based invalidation path.
    pub fn decode(version: u32, cap: u64, ecap: u64) -> Result<Self, DmaError> {
        if (version as u8) & VERSION_MAJOR_MASK != 0x10 {
            return Err(DmaError::Unsupported);
        }

        let physical_address_width = (((cap >> CAP_MGAW_SHIFT) & 0x3f) + 1) as u8;
        if physical_address_width < 32 || physical_address_width > 64 {
            return Err(DmaError::Unsupported);
        }
        let supported_widths = ((cap >> CAP_SAGAW_SHIFT) & 0x1f) as u8;
        let (iova_width, address_width_encoding) = if supported_widths & (1 << 1) != 0 {
            (39, 1)
        } else if supported_widths & (1 << 2) != 0 {
            (48, 2)
        } else {
            return Err(DmaError::Unsupported);
        };

        let fault_register_offset = (((cap >> CAP_FAULT_OFFSET_SHIFT) & 0x3ff) as usize) * 16;
        let fault_register_count = (((cap >> CAP_FAULT_COUNT_SHIFT) & 0xff) as usize) + 1;
        let fault_end = fault_register_offset
            .checked_add(
                fault_register_count
                    .checked_mul(16)
                    .ok_or(DmaError::Unsupported)?,
            )
            .ok_or(DmaError::Unsupported)?;
        let iotlb_register_offset = (((ecap >> ECAP_IOTLB_OFFSET_SHIFT) & 0x3ff) as usize) * 16;
        let iotlb_end = iotlb_register_offset
            .checked_add(8)
            .ok_or(DmaError::Unsupported)?;
        if iotlb_register_offset == 0 || iotlb_end > 64 * 1024 || fault_end > 64 * 1024 {
            return Err(DmaError::Unsupported);
        }

        Ok(Self {
            version: version as u8,
            physical_address_width,
            iova_width,
            address_width_encoding,
            coherent_page_walks: ecap & 1 != 0,
            caching_mode: cap & (1 << 7) != 0,
            fault_register_offset,
            fault_register_count,
            iotlb_register_offset,
            register_bytes: fault_end
                .max(iotlb_end)
                .max(0x1000),
        })
    }

    pub fn contains_physical_range(&self, start: u64, end: u64) -> bool {
        start < end
            && (self.physical_address_width == 64 || end <= (1u64 << self.physical_address_width))
    }

    pub fn contains_iova_range(&self, start: u64, end: u64) -> bool {
        start < end && end <= (1u64 << self.iova_width)
    }
}

/// Indices used to walk a 4 KiB-page second-level translation tree, root first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageTableIndices {
    pub entries: [usize; 4],
    pub levels: u8,
}

pub fn page_table_indices(iova: u64, width: u8) -> Result<PageTableIndices, DmaError> {
    let levels = match width {
        39 => 3,
        48 => 4,
        _ => return Err(DmaError::Unsupported),
    };
    if iova >= (1u64 << width) {
        return Err(DmaError::InvalidRange);
    }
    let mut entries = [0; 4];
    for (level, entry) in entries
        .iter_mut()
        .take(levels)
        .enumerate()
    {
        let shift = 12 + 9 * (levels as usize - level - 1);
        *entry = ((iova >> shift) & 0x1ff) as usize;
    }
    Ok(PageTableIndices {
        entries,
        levels: levels as u8,
    })
}

/// Encode a second-level leaf PTE for one page. Intel VT-d PTE bits 0 and 1 are read/write.
pub fn second_level_pte(
    physical: u64,
    physical_width: u8,
    permissions: DmaPermissions,
) -> Result<u64, DmaError> {
    if !physical.is_multiple_of(PAGE_SIZE as u64) || !permissions.valid() {
        return Err(DmaError::InvalidRange);
    }
    let end = physical
        .checked_add(PAGE_SIZE as u64)
        .ok_or(DmaError::InvalidRange)?;
    if physical_width < 64 && end > (1u64 << physical_width) {
        return Err(DmaError::InvalidRange);
    }
    Ok(physical | u64::from(permissions.0))
}

/// Encode a present context entry for a 39- or 48-bit second-level root.
pub fn context_entry(
    root: u64,
    domain_id: u16,
    address_width_encoding: u8,
) -> Result<(u64, u64), DmaError> {
    if !root.is_multiple_of(PAGE_SIZE as u64)
        || domain_id == 0
        || !matches!(address_width_encoding, 1 | 2)
    {
        return Err(DmaError::InvalidRange);
    }
    Ok((
        root | 1,
        (address_width_encoding as u64) | ((domain_id as u64) << 8),
    ))
}

pub fn root_entry(context_table: u64) -> Result<(u64, u64), DmaError> {
    if !context_table.is_multiple_of(PAGE_SIZE as u64) || context_table == 0 {
        return Err(DmaError::InvalidRange);
    }
    Ok((context_table | 1, 0))
}

#[cfg(test)]
mod tests {
    use super::Capabilities;
    use crate::{DmaError, DmaPermissions};

    #[test]
    fn decodes_a_39_bit_qemu_unit() {
        let cap = (38u64 << 16) | (1 << 9) | (0x22 << 24) | (1 << 7);
        let ecap = 1 | (0x40 << 8);
        let decoded = Capabilities::decode(0x10, cap, ecap).unwrap();
        assert_eq!(decoded.iova_width, 39);
        assert_eq!(decoded.address_width_encoding, 1);
        assert_eq!(decoded.physical_address_width, 39);
        assert_eq!(decoded.fault_register_offset, 0x220);
        assert_eq!(decoded.iotlb_register_offset, 0x400);
        assert!(decoded.coherent_page_walks);
        assert!(decoded.caching_mode);
        assert!(decoded.contains_iova_range(0x1000, 0x2000));
        assert!(!decoded.contains_iova_range(1 << 39, (1 << 39) + 0x1000));
    }

    #[test]
    fn chooses_48_bit_tables_when_the_unit_does_not_support_39_bits() {
        let cap = (38u64 << 16) | (1 << 10) | (0x20 << 24);
        let ecap = 0x40 << 8;
        let decoded = Capabilities::decode(0x10, cap, ecap).unwrap();
        assert_eq!(decoded.iova_width, 48);
        assert_eq!(decoded.address_width_encoding, 2);
        assert!(decoded.contains_physical_range(0, 1 << 39));
        assert!(!decoded.contains_physical_range(0, (1 << 39) + 1));
    }

    #[test]
    fn decodes_the_laptop_vtd_capability_snapshot() {
        let decoded = Capabilities::decode(0x10, 0xd200_8c40_6604_62, 0x00f0_50da).unwrap();
        assert_eq!(decoded.physical_address_width, 39);
        assert_eq!(decoded.iova_width, 48);
        assert_eq!(decoded.fault_register_offset, 0x400);
        assert_eq!(decoded.iotlb_register_offset, 0x500);
    }

    #[test]
    fn rejects_missing_translation_widths_and_missing_iotlb_registers() {
        assert_eq!(Capabilities::decode(0x20, 0, 0), Err(DmaError::Unsupported));
        assert_eq!(
            Capabilities::decode(0x10, 38u64 << 16, 0),
            Err(DmaError::Unsupported)
        );

        let cap = (38u64 << 16) | (1 << 9);
        assert_eq!(
            Capabilities::decode(0x10, cap, 1),
            Err(DmaError::Unsupported)
        );
    }

    #[test]
    fn computes_39_and_48_bit_table_indices_and_rejects_out_of_range_iovas() {
        assert_eq!(
            super::page_table_indices(0x1234_5678, 39).unwrap(),
            super::PageTableIndices {
                entries: [0, 0x91, 0x145, 0],
                levels: 3
            }
        );
        assert_eq!(
            super::page_table_indices(0x1234_5678_9abc, 48).unwrap(),
            super::PageTableIndices {
                entries: [0x24, 0xd1, 0xb3, 0x189],
                levels: 4
            }
        );
        assert_eq!(
            super::page_table_indices(1 << 39, 39),
            Err(DmaError::InvalidRange)
        );
    }

    #[test]
    fn encodes_permission_limited_leaf_and_context_entries() {
        let pte = super::second_level_pte(0x1234_5000, 39, DmaPermissions::DEVICE_WRITE).unwrap();
        assert_eq!(pte, 0x1234_5002);
        assert_eq!(super::context_entry(0x2000, 7, 1).unwrap(), (0x2001, 0x701));
        assert_eq!(super::root_entry(0x3000).unwrap(), (0x3001, 0));
        assert_eq!(
            super::second_level_pte(0x1234_5001, 39, DmaPermissions::DEVICE_READ),
            Err(DmaError::InvalidRange)
        );
        assert_eq!(
            super::second_level_pte(0x1234_5000, 39, DmaPermissions(0)),
            Err(DmaError::InvalidRange)
        );
    }
}
