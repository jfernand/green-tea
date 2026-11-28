use super::paging;
use crate::kmem::FrameAllocation;
use crate::platform::{Board, Platform};
use core::arch::asm;
use core::arch::x86_64::__cpuid;
use core::hint::spin_loop;
use core::ops::RangeInclusive;
use core::ptr::{read_volatile, write_volatile};
use green_tea_acpi::dmar::{
    DmarScopeOwner, DmarScopeType, DmarTable, PciFunctionInfo, PciRequesterId,
};
use green_tea_dma::intel::{self, Capabilities as VtdCapabilities};
use green_tea_dma::{
    DeviceId, DmaBufferOwner, DmaDomain, DmaError, DmaPermissions, IommuBackend, PAGE_SIZE,
};
use green_tea_memory::PhysicalRange;
use green_tea_pci::{Ecam, Function};

const EDU_VENDOR: u16 = 0x1234;
const EDU_DEVICE: u16 = 0x11e8;
const EDU_BAR_BYTES: usize = 0x10_0000;
const EDU_BUFFER: u64 = 0x4_0000;
const EDU_DMA_SOURCE: usize = 0x80;
const EDU_DMA_DESTINATION: usize = 0x88;
const EDU_DMA_COUNT: usize = 0x90;
const EDU_DMA_COMMAND: usize = 0x98;
const EDU_DMA_BUSY: u32 = 1;

const GCMD: usize = 0x18;
const GSTS: usize = 0x1c;
const RTADDR: usize = 0x20;
const CCMD: usize = 0x28;
const FSTS: usize = 0x34;
const GCMD_WBF: u32 = 1 << 27;
const GCMD_SRTP: u32 = 1 << 30;
const GCMD_TE: u32 = 1 << 31;
const GCMD_STATE: u32 = GCMD_TE | (1 << 25) | (1 << 26);
const GSTS_WBFS: u32 = 1 << 27;
const GSTS_RTPS: u32 = 1 << 30;
const GSTS_TES: u32 = 1 << 31;
const CCMD_ICC: u64 = 1 << 63;
const CCMD_GLOBAL: u64 = 1 << 61;
const IOTLB_IVT: u64 = 1 << 63;
const IOTLB_GLOBAL: u64 = 1 << 60;
const FAULT_PENDING: u32 = 1 << 1;
const FAULT_OVERFLOW: u32 = 1;
const FAULT_PRESENT: u64 = 1 << 63;
const FAULT_READ: u64 = 1 << 62;
const MAX_TABLE_PAGES: usize = 64;
const MAX_POLLS: usize = 1_000_000;
const SOURCE_IOVA: usize = 0x1000;
const DESTINATION_IOVA: usize = 0x2000;
const READ_ONLY_IOVA: usize = 0x3000;
const TRANSFER_BYTES: usize = 32;
const MAX_TEST_PCI_FUNCTIONS: usize = 256;

#[repr(C, align(4096))]
struct AlignedPage([u8; PAGE_SIZE]);

static mut DMA_SOURCE_PAGE: AlignedPage = AlignedPage([0; PAGE_SIZE]);
static mut DMA_DESTINATION_PAGE: AlignedPage = AlignedPage([0; PAGE_SIZE]);
static mut DMA_SENTINEL_PAGE: AlignedPage = AlignedPage([0; PAGE_SIZE]);

struct StaticPage(usize);

impl StaticPage {
    fn new(address: usize) -> Self {
        Self(address)
    }
}

// SAFETY: this test module privately owns each aligned static page and creates at most one
// owner for a page at a time. Dropping this token does not free static memory.
unsafe impl DmaBufferOwner for StaticPage {
    fn range(&self) -> PhysicalRange {
        PhysicalRange::new(self.0, PAGE_SIZE, PAGE_SIZE).expect("DMA test page is aligned")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Fault {
    source_id: u16,
    address: u64,
    read: bool,
    reason: u8,
}

pub fn run_edu_dma_test(
    ecam: Ecam,
    buses: RangeInclusive<u8>,
    dmar: &DmarTable,
) -> Result<(), &'static str> {
    crate::println!(
        "VT-d DMAR: HAW={} flags={:#x} units={} RMRRs={} scopes={}",
        dmar.host_address_width(),
        dmar.flags(),
        dmar.remapping_units()
            .len(),
        dmar.reserved_regions()
            .len(),
        dmar.scopes()
            .count()
    );
    if dmar
        .remapping_units()
        .len()
        != 1
        || dmar.remapping_units()[0].segment != 0
        || !dmar
            .reserved_regions()
            .is_empty()
        || dmar
            .scopes()
            .any(|scope| match scope.owner {
                DmarScopeOwner::ReservedRegion(_) => true,
                DmarScopeOwner::RemappingUnit(_) => !matches!(
                    scope.kind,
                    DmarScopeType::Endpoint | DmarScopeType::IoApic | DmarScopeType::Hpet
                ),
            })
    {
        return Err("DMAR topology is outside the single-unit test profile");
    }

    let placeholder = PciFunctionInfo::endpoint(PciRequesterId {
        segment: u16::MAX,
        bus: 0,
        device: 0,
        function: 0,
    });
    let mut topology = [placeholder; MAX_TEST_PCI_FUNCTIONS];
    let mut topology_count = 0;
    let mut topology_overflow = false;
    let mut has_bridge = false;
    let mut edu = None;
    let mut duplicate_edu = false;
    ecam.for_each_function_on(buses.clone(), |function| {
        if topology_count == topology.len() {
            topology_overflow = true;
        } else {
            let requester = PciRequesterId {
                segment: 0,
                bus: function.bus,
                device: function.device,
                function: function.function,
            };
            let header_type = ecam.read_u8(function, 0x0e) & 0x7f;
            has_bridge |= header_type != 0;
            topology[topology_count] = match header_type {
                0 => PciFunctionInfo::endpoint(requester),
                1 => PciFunctionInfo::bridge(
                    requester,
                    ecam.read_u8(function, 0x18),
                    ecam.read_u8(function, 0x19),
                    ecam.read_u8(function, 0x1a),
                ),
                other => PciFunctionInfo::other(requester, other),
            };
            topology_count += 1;
        }
        if ecam.vendor_id(function) == EDU_VENDOR && ecam.device_id(function) == EDU_DEVICE {
            if edu
                .replace(function)
                .is_some()
            {
                duplicate_edu = true;
            }
        }
    });
    let edu = edu.ok_or("QEMU EDU DMA endpoint was not found")?;
    if topology_overflow {
        return Err("PCI topology exceeds the bounded QEMU proof inventory");
    }
    if duplicate_edu || edu.bus != 0 {
        return Err("EDU must be a unique function directly on PCI bus zero");
    }
    if has_bridge {
        return Err("the QEMU proof profile supports only endpoint functions, without PCI bridges");
    }
    let edu_requester = PciRequesterId {
        segment: 0,
        bus: edu.bus,
        device: edu.device,
        function: edu.function,
    };
    let unit = dmar
        .resolve_remapping_unit(edu_requester, &topology[..topology_count])
        .map_err(|_| "EDU could not be resolved to one unambiguous VT-d unit")?;
    if unit != 0 {
        return Err("EDU is not routed to the single-unit QEMU proof remapper");
    }
    let mut bus_master_left_enabled = false;
    ecam.for_each_function_on(buses.clone(), |function| {
        ecam.disable_bus_master(function);
        bus_master_left_enabled |= ecam.bus_master_enabled(function);
    });
    if bus_master_left_enabled {
        return Err("could not disable bus mastering across the PCI window");
    }
    let bar = ecam
        .bar(edu, 0)
        .ok_or("EDU BAR0 is unavailable")?;
    if bar == 0 || bar > u64::from(u32::MAX) {
        return Err("EDU BAR0 is outside the identity-mapped physical window");
    }
    paging::map_device(bar as usize, EDU_BAR_BYTES).map_err(|_| "could not map EDU BAR0")?;
    ecam.enable_memory(edu);

    let mut backend = VtdBackend::new(ecam, edu, dmar)?;
    let device = backend.device;
    let register_base = backend.register_base;
    let capabilities = backend.capabilities;
    let source = &raw const DMA_SOURCE_PAGE as usize;
    let destination = &raw const DMA_DESTINATION_PAGE as usize;
    let sentinel = &raw const DMA_SENTINEL_PAGE as usize;
    if source == SOURCE_IOVA || destination == DESTINATION_IOVA {
        return Err("DMA proof requires non-identity input and output mappings");
    }
    let expected: [u8; TRANSFER_BYTES] = core::array::from_fn(|index| {
        (index as u8)
            .wrapping_mul(17)
            .wrapping_add(3)
    });
    unsafe {
        for (index, byte) in expected
            .iter()
            .copied()
            .enumerate()
        {
            write_volatile((source as *mut u8).add(index), byte);
            write_volatile((destination as *mut u8).add(index), 0);
            write_volatile((sentinel as *mut u8).add(index), 0xa5);
        }
    }

    let mut domain = DmaDomain::<_, StaticPage, 4>::assign(&mut backend, device)
        .map_err(|_| "EDU domain attach failed")?;
    let source_handle = domain
        .map_buffer(
            StaticPage::new(source),
            SOURCE_IOVA,
            DmaPermissions::DEVICE_READ,
        )
        .map_err(|(_, _)| "could not map the allowed EDU source page")?;
    let destination_handle = domain
        .map_buffer(
            StaticPage::new(destination),
            DESTINATION_IOVA,
            DmaPermissions::DEVICE_WRITE,
        )
        .map_err(|(_, _)| "could not map the allowed EDU destination page")?;
    domain
        .resume()
        .map_err(|_| "could not enable EDU DMA after mapping")?;

    clear_faults(register_base, &capabilities);
    edu_dma_read(bar as usize, SOURCE_IOVA as u64, TRANSFER_BYTES)?;
    edu_dma_write(bar as usize, DESTINATION_IOVA as u64, TRANSFER_BYTES)?;
    if read_fault(register_base, &capabilities).is_some() {
        return Err("allowed EDU DMA generated a VT-d fault");
    }
    unsafe {
        for (index, expected) in expected
            .iter()
            .copied()
            .enumerate()
        {
            if read_volatile((destination as *const u8).add(index)) != expected {
                return Err("allowed EDU DMA did not copy the expected bytes");
            }
        }
    }

    domain
        .quiesce()
        .map_err(|_| "could not quiesce EDU after the allowed transfer")?;
    let read_only_handle = domain
        .map_buffer(
            StaticPage::new(sentinel),
            READ_ONLY_IOVA,
            DmaPermissions::DEVICE_READ,
        )
        .map_err(|(_, _)| "could not map the read-only permission test page")?;
    domain
        .resume()
        .map_err(|_| "could not resume EDU for the permission test")?;
    clear_faults(register_base, &capabilities);
    edu_dma_write(bar as usize, READ_ONLY_IOVA as u64, 1)?;
    let permission_fault = wait_fault(
        register_base,
        &capabilities,
        device,
        READ_ONLY_IOVA as u64,
        false,
    )?;
    if permission_fault.reason != 5 {
        return Err("denied EDU write reported an unexpected VT-d fault reason");
    }
    unsafe {
        for index in 0..TRANSFER_BYTES {
            if read_volatile((sentinel as *const u8).add(index)) != 0xa5 {
                return Err("write to a read-only DMA mapping changed the protected sentinel");
            }
        }
    }

    domain
        .quiesce()
        .map_err(|_| "could not quiesce EDU after the permission test")?;
    domain
        .unmap_buffer(read_only_handle)
        .map_err(|_| "could not revoke the read-only test mapping")?;
    domain
        .unmap_buffer(destination_handle)
        .map_err(|_| "could not revoke the EDU destination mapping")?;
    domain
        .unmap_buffer(source_handle)
        .map_err(|_| "could not revoke the EDU source mapping")?;
    domain
        .resume()
        .map_err(|_| "could not resume EDU for unmapped-access checks")?;

    clear_faults(register_base, &capabilities);
    edu_dma_write(bar as usize, sentinel as u64, 1)?;
    wait_fault(register_base, &capabilities, device, sentinel as u64, false)?;
    unsafe {
        for index in 0..TRANSFER_BYTES {
            if read_volatile((sentinel as *const u8).add(index)) != 0xa5 {
                return Err("unmapped DMA write changed the protected sentinel");
            }
        }
    }

    clear_faults(register_base, &capabilities);
    edu_dma_read(bar as usize, sentinel as u64, 1)?;
    wait_fault(register_base, &capabilities, device, sentinel as u64, true)?;

    clear_faults(register_base, &capabilities);
    edu_dma_read(bar as usize, SOURCE_IOVA as u64, 1)?;
    let revocation_fault = wait_fault(
        register_base,
        &capabilities,
        device,
        SOURCE_IOVA as u64,
        true,
    )?;
    if revocation_fault.address & !(PAGE_SIZE as u64 - 1) != SOURCE_IOVA as u64 {
        return Err("VT-d revocation fault reported the wrong IOVA");
    }

    if let Err((domain, error)) = domain.teardown() {
        crate::println!("VT-d teardown error: {error:?}");
        drop(domain);
        return Err("EDU DMA domain teardown failed");
    }
    crate::println!("VT-d EDU: allowed DMA, write denial and mapping revocation verified");
    Ok(())
}

struct VtdBackend {
    ecam: Ecam,
    edu: Function,
    edu_bar: usize,
    device: DeviceId,
    register_base: usize,
    capabilities: VtdCapabilities,
    cache_line: usize,
    root_table: Option<FrameAllocation>,
    context_table: Option<FrameAllocation>,
    second_level_root: Option<FrameAllocation>,
    page_tables: [Option<FrameAllocation>; MAX_TABLE_PAGES],
    attached: bool,
    running: bool,
    enabled: bool,
    hardware_uncertain: bool,
    must_leak_tables: bool,
    poisoned: bool,
}

impl VtdBackend {
    fn new(ecam: Ecam, edu: Function, dmar: &DmarTable) -> Result<Self, &'static str> {
        let unit = dmar.remapping_units()[0];
        let register_base =
            usize::try_from(unit.register_base).map_err(|_| "VT-d register base is too high")?;
        paging::map_device(register_base, PAGE_SIZE).map_err(|_| "could not map VT-d registers")?;
        let version = unsafe { mmio_read32(register_base, 0) };
        let cap = unsafe { mmio_read64(register_base, 8) };
        let ecap = unsafe { mmio_read64(register_base, 0x10) };
        let capabilities = VtdCapabilities::decode(version, cap, ecap)
            .map_err(|_| "unsupported VT-d capabilities")?;
        if capabilities.physical_address_width != dmar.host_address_width() {
            return Err("DMAR host address width disagrees with VT-d capabilities");
        }
        let register_bytes = capabilities
            .register_bytes
            .next_multiple_of(PAGE_SIZE);
        paging::map_device(register_base, register_bytes)
            .map_err(|_| "could not map the complete VT-d register window")?;
        if unsafe { mmio_read32(register_base, GSTS) } & GSTS_TES != 0 {
            return Err("VT-d translation was already enabled before ownership transfer");
        }
        if !capabilities.coherent_page_walks
            && let Some(cache_line) = cache_line_size()
        {
            let device = pci_device_id(edu);
            let mut backend =
                Self::allocate_tables(ecam, edu, device, register_base, capabilities, cache_line)?;
            backend.enable_translation()?;
            return Ok(backend);
        }
        if capabilities.coherent_page_walks {
            let cache_line = cache_line_size().unwrap_or(64);
            let device = pci_device_id(edu);
            let mut backend =
                Self::allocate_tables(ecam, edu, device, register_base, capabilities, cache_line)?;
            backend.enable_translation()?;
            return Ok(backend);
        }
        Err("VT-d page-walk cache maintenance is unsupported on this CPU")
    }

    fn allocate_tables(
        ecam: Ecam,
        edu: Function,
        device: DeviceId,
        register_base: usize,
        capabilities: VtdCapabilities,
        cache_line: usize,
    ) -> Result<Self, &'static str> {
        let root_table = allocate_table_page(&capabilities)?;
        let context_table = allocate_table_page(&capabilities)?;
        let second_level_root = allocate_table_page(&capabilities)?;
        let mut backend = Self {
            ecam,
            edu,
            edu_bar: 0,
            device,
            register_base,
            capabilities,
            cache_line,
            root_table: Some(root_table),
            context_table: Some(context_table),
            second_level_root: Some(second_level_root),
            page_tables: core::array::from_fn(|_| None),
            attached: false,
            running: false,
            enabled: false,
            hardware_uncertain: false,
            must_leak_tables: false,
            poisoned: false,
        };
        let context = backend
            .context_table
            .as_ref()
            .unwrap()
            .address() as u64;
        let (low, high) =
            intel::root_entry(context).map_err(|_| "invalid VT-d context table address")?;
        backend.write_table_entry(
            backend
                .root_table
                .as_ref()
                .unwrap()
                .address(),
            0,
            low,
        )?;
        backend.write_table_entry(
            backend
                .root_table
                .as_ref()
                .unwrap()
                .address(),
            1,
            high,
        )?;
        backend.edu_bar = ecam
            .bar(edu, 0)
            .ok_or("EDU BAR0 is unavailable")? as usize;
        Ok(backend)
    }

    fn enable_translation(&mut self) -> Result<(), &'static str> {
        let root = self
            .root_table
            .as_ref()
            .unwrap()
            .address() as u64;
        self.flush_range(root as usize, PAGE_SIZE);
        unsafe { mmio_write64(self.register_base, RTADDR, root) };
        self.hardware_uncertain = true;
        self.write_gcmd(GCMD_SRTP, 0);
        if !self.wait_status(GSTS_RTPS, true) {
            return Err("VT-d root table activation timed out");
        }
        if self
            .invalidate_context()
            .is_err()
            || self
                .invalidate_iotlb()
                .is_err()
        {
            self.must_leak_tables = true;
            self.poisoned = true;
            return Err("VT-d cache invalidation failed during setup");
        }
        self.write_gcmd(GCMD_TE, 0);
        if !self.wait_status(GSTS_TES, true) {
            return Err("VT-d translation enable timed out");
        }
        self.enabled = true;
        self.hardware_uncertain = false;
        Ok(())
    }

    fn write_gcmd(&self, set: u32, clear: u32) {
        let mut state = unsafe { mmio_read32(self.register_base, GSTS) } & GCMD_STATE;
        state &= !clear;
        unsafe { mmio_write32(self.register_base, GCMD, state | set) };
    }

    fn wait_status(&self, mask: u32, set: bool) -> bool {
        for _ in 0..MAX_POLLS {
            let value = unsafe { mmio_read32(self.register_base, GSTS) } & mask != 0;
            if value == set {
                return true;
            }
            spin_loop();
        }
        false
    }

    fn flush_range(&self, address: usize, size: usize) {
        if !self
            .capabilities
            .coherent_page_walks
        {
            let first = address & !(self.cache_line - 1);
            let end = address.saturating_add(size);
            let mut line = first;
            while line < end {
                unsafe { asm!("clflush [{}]", in(reg) line, options(nostack, preserves_flags)) };
                line = line.saturating_add(self.cache_line);
            }
        }
        unsafe { asm!("mfence", options(nostack, preserves_flags)) };
    }

    fn flush_write_buffer(&self) -> Result<(), DmaError> {
        if self
            .capabilities
            .caching_mode
        {
            self.write_gcmd(GCMD_WBF, 0);
            for _ in 0..MAX_POLLS {
                if unsafe { mmio_read32(self.register_base, GSTS) } & GSTS_WBFS == 0 {
                    return Ok(());
                }
                spin_loop();
            }
            return Err(DmaError::Backend);
        }
        unsafe { asm!("mfence", options(nostack, preserves_flags)) };
        Ok(())
    }

    fn invalidate_context(&self) -> Result<(), DmaError> {
        self.flush_write_buffer()?;
        unsafe { mmio_write64(self.register_base, CCMD, CCMD_ICC | CCMD_GLOBAL) };
        for _ in 0..MAX_POLLS {
            if unsafe { mmio_read64(self.register_base, CCMD) } & CCMD_ICC == 0 {
                return Ok(());
            }
            spin_loop();
        }
        Err(DmaError::Backend)
    }

    fn invalidate_iotlb(&self) -> Result<(), DmaError> {
        self.flush_write_buffer()?;
        let register = self
            .capabilities
            .iotlb_register_offset
            + 8;
        unsafe { mmio_write64(self.register_base, register, IOTLB_IVT | IOTLB_GLOBAL) };
        for _ in 0..MAX_POLLS {
            if unsafe { mmio_read64(self.register_base, register) } & IOTLB_IVT == 0 {
                return Ok(());
            }
            spin_loop();
        }
        Err(DmaError::Backend)
    }

    fn write_table_entry(
        &self,
        table: usize,
        index: usize,
        value: u64,
    ) -> Result<(), &'static str> {
        if index >= PAGE_SIZE / 8 {
            return Err("VT-d page-table index out of bounds");
        }
        unsafe { write_volatile((table as *mut u64).add(index), value) };
        self.flush_range(table + index * 8, 8);
        Ok(())
    }

    fn allocate_table(&mut self) -> Result<u64, DmaError> {
        let slot = self
            .page_tables
            .iter()
            .position(Option::is_none)
            .ok_or(DmaError::Capacity)?;
        let page = allocate_table_page(&self.capabilities).map_err(|_| DmaError::OutOfMemory)?;
        let address = page.address();
        unsafe { core::ptr::write_bytes(address as *mut u8, 0, PAGE_SIZE) };
        self.flush_range(address, PAGE_SIZE);
        self.page_tables[slot] = Some(page);
        Ok(address as u64)
    }

    fn leaf_entry(&mut self, iova: u64, create: bool) -> Result<Option<*mut u64>, DmaError> {
        let indices = intel::page_table_indices(
            iova,
            self.capabilities
                .iova_width,
        )?;
        let mut table = self
            .second_level_root
            .as_ref()
            .unwrap()
            .address() as u64;
        for level in 0..usize::from(indices.levels) {
            let index = indices.entries[level];
            let entry = unsafe {
                (table as *const u64)
                    .add(index)
                    .read_volatile()
            };
            let last = level + 1 == usize::from(indices.levels);
            if last {
                return Ok(Some(unsafe { (table as *mut u64).add(index) }));
            }
            if entry & 3 == 3 {
                table = entry & !0xfff;
            } else if entry & 3 == 0 && create {
                let next = self.allocate_table()?;
                self.write_table_entry(table as usize, index, next | 3)
                    .map_err(|_| DmaError::Backend)?;
                table = next;
            } else {
                return Ok(None);
            }
        }
        Err(DmaError::InvalidRange)
    }

    fn clear_pages(&mut self, iova: u64, count: usize) {
        for page in 0..count {
            let address = iova + (page * PAGE_SIZE) as u64;
            if let Ok(Some(entry)) = self.leaf_entry(address, false) {
                unsafe { write_volatile(entry, 0) };
                self.flush_range(entry as usize, 8);
            }
        }
    }

    fn rollback_pages(&mut self, iova: u64, count: usize) {
        self.clear_pages(iova, count);
        if count != 0
            && self
                .invalidate_iotlb()
                .is_err()
        {
            self.must_leak_tables = true;
            self.poisoned = true;
        }
    }

    fn wait_edu_idle(&self) -> Result<(), DmaError> {
        for _ in 0..MAX_POLLS {
            if unsafe { mmio_read32(self.edu_bar, EDU_DMA_COMMAND) } & EDU_DMA_BUSY == 0 {
                return Ok(());
            }
            spin_loop();
        }
        Err(DmaError::Backend)
    }

    fn disable_translation(&mut self) -> Result<(), DmaError> {
        self.write_gcmd(0, GCMD_TE);
        if !self.wait_status(GSTS_TES, false) {
            return Err(DmaError::Backend);
        }
        unsafe { mmio_write64(self.register_base, RTADDR, 0) };
        self.enabled = false;
        self.hardware_uncertain = false;
        Ok(())
    }
}

unsafe impl IommuBackend for VtdBackend {
    type Domain = u16;

    fn attach(&mut self, device: DeviceId) -> Result<Self::Domain, DmaError> {
        if self.attached || self.poisoned || device != self.device || !self.enabled {
            return Err(DmaError::DeviceBusy);
        }
        let context_index = usize::from(device.device()) * 8 + usize::from(device.function());
        let context = self
            .context_table
            .as_ref()
            .unwrap()
            .address();
        let entry = context + context_index * 16;
        let current = unsafe { read_volatile(entry as *const u64) };
        if current != 0 {
            return Err(DmaError::DeviceBusy);
        }
        let root = self
            .second_level_root
            .as_ref()
            .unwrap()
            .address() as u64;
        let (low, high) = intel::context_entry(
            root,
            1,
            self.capabilities
                .address_width_encoding,
        )?;
        unsafe {
            write_volatile(entry as *mut u64, low);
            write_volatile((entry + 8) as *mut u64, high);
        }
        self.flush_range(entry, 16);
        if self
            .invalidate_context()
            .is_err()
        {
            self.must_leak_tables = true;
            self.poisoned = true;
            return Err(DmaError::Backend);
        }
        self.attached = true;
        Ok(1)
    }

    fn map(
        &mut self,
        domain: Self::Domain,
        iova: usize,
        physical: PhysicalRange,
        permissions: DmaPermissions,
    ) -> Result<(), DmaError> {
        if domain != 1 || !self.attached || self.running || self.poisoned {
            return Err(DmaError::DeviceBusy);
        }
        let start = u64::try_from(physical.start()).map_err(|_| DmaError::InvalidRange)?;
        let end = u64::try_from(physical.end()).map_err(|_| DmaError::InvalidRange)?;
        let iova_start = u64::try_from(iova).map_err(|_| DmaError::InvalidRange)?;
        let iova_end = iova_start
            .checked_add(physical.len() as u64)
            .ok_or(DmaError::InvalidRange)?;
        if !self
            .capabilities
            .contains_physical_range(start, end)
            || !self
                .capabilities
                .contains_iova_range(iova_start, iova_end)
        {
            return Err(DmaError::InvalidRange);
        }
        let count = physical.len() / PAGE_SIZE;
        let mut mapped = 0;
        while mapped < count {
            let iova_page = iova_start + (mapped * PAGE_SIZE) as u64;
            let physical_page = start + (mapped * PAGE_SIZE) as u64;
            let entry = match self.leaf_entry(iova_page, true) {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    self.rollback_pages(iova_start, mapped);
                    return Err(DmaError::MappingOverlap);
                }
                Err(error) => {
                    self.rollback_pages(iova_start, mapped);
                    return Err(error);
                }
            };
            if unsafe { read_volatile(entry) } != 0 {
                self.rollback_pages(iova_start, mapped);
                return Err(DmaError::MappingOverlap);
            }
            let pte = intel::second_level_pte(
                physical_page,
                self.capabilities
                    .physical_address_width,
                permissions,
            )?;
            unsafe { write_volatile(entry, pte) };
            self.flush_range(entry as usize, 8);
            mapped += 1;
        }
        if self
            .invalidate_iotlb()
            .is_err()
        {
            self.clear_pages(iova_start, mapped);
            self.must_leak_tables = true;
            self.poisoned = true;
            return Err(DmaError::Backend);
        }
        Ok(())
    }

    fn quiesce(&mut self, domain: Self::Domain) -> Result<(), DmaError> {
        if domain != 1 || !self.attached {
            return Err(DmaError::InvalidDevice);
        }
        self.ecam
            .disable_bus_master(self.edu);
        if self
            .ecam
            .bus_master_enabled(self.edu)
        {
            return Err(DmaError::Backend);
        }
        self.wait_edu_idle()?;
        self.running = false;
        Ok(())
    }

    fn resume(&mut self, domain: Self::Domain) -> Result<(), DmaError> {
        if domain != 1 || !self.attached || !self.enabled || self.poisoned || self.running {
            return Err(DmaError::DeviceBusy);
        }
        // SAFETY: only the EDU function is enabled, it has a translated context, and every
        // mapped page was installed and invalidated while the function was quiesced.
        unsafe {
            self.ecam
                .enable_bus_master(self.edu)
        };
        if !self
            .ecam
            .bus_master_enabled(self.edu)
        {
            return Err(DmaError::Backend);
        }
        self.running = true;
        Ok(())
    }

    fn unmap(&mut self, domain: Self::Domain, iova: usize, size: usize) -> Result<(), DmaError> {
        if domain != 1
            || !self.attached
            || self.running
            || !iova.is_multiple_of(PAGE_SIZE)
            || !size.is_multiple_of(PAGE_SIZE)
        {
            return Err(DmaError::NotQuiesced);
        }
        let iova = iova as u64;
        let count = size / PAGE_SIZE;
        for page in 0..count {
            let address = iova + (page * PAGE_SIZE) as u64;
            let entry = self
                .leaf_entry(address, false)?
                .ok_or(DmaError::InvalidMapping)?;
            if unsafe { read_volatile(entry) } & 3 == 0 {
                return Err(DmaError::InvalidMapping);
            }
            unsafe { write_volatile(entry, 0) };
            self.flush_range(entry as usize, 8);
        }
        self.invalidate_iotlb()
            .map_err(|_| {
                self.must_leak_tables = true;
                self.poisoned = true;
                DmaError::Backend
            })
    }

    fn detach(&mut self, domain: Self::Domain) -> Result<(), DmaError> {
        if domain != 1 || !self.attached || self.running {
            return Err(DmaError::DeviceBusy);
        }
        self.ecam
            .disable_bus_master(self.edu);
        if self
            .ecam
            .bus_master_enabled(self.edu)
        {
            return Err(DmaError::Backend);
        }
        self.wait_edu_idle()?;
        let context_index = usize::from(
            self.device
                .device(),
        ) * 8
            + usize::from(
                self.device
                    .function(),
            );
        let context = self
            .context_table
            .as_ref()
            .unwrap()
            .address()
            + context_index * 16;
        unsafe {
            write_volatile(context as *mut u64, 0);
            write_volatile((context + 8) as *mut u64, 0);
        }
        self.flush_range(context, 16);
        if self
            .invalidate_context()
            .is_err()
        {
            self.must_leak_tables = true;
            self.poisoned = true;
            return Err(DmaError::Backend);
        }
        self.disable_translation()?;
        self.attached = false;
        Ok(())
    }
}

impl Drop for VtdBackend {
    fn drop(&mut self) {
        self.ecam
            .disable_bus_master(self.edu);
        let quiesced = !self
            .ecam
            .bus_master_enabled(self.edu)
            && self
                .wait_edu_idle()
                .is_ok();
        let disabled = if self.enabled || self.hardware_uncertain {
            self.disable_translation()
                .is_ok()
        } else {
            true
        };
        if !quiesced || !disabled || self.must_leak_tables {
            if let Some(page) = self
                .root_table
                .take()
            {
                core::mem::forget(page);
            }
            if let Some(page) = self
                .context_table
                .take()
            {
                core::mem::forget(page);
            }
            if let Some(page) = self
                .second_level_root
                .take()
            {
                core::mem::forget(page);
            }
            for page in &mut self.page_tables {
                if let Some(page) = page.take() {
                    core::mem::forget(page);
                }
            }
        }
    }
}

fn allocate_table_page(capabilities: &VtdCapabilities) -> Result<FrameAllocation, &'static str> {
    let page = FrameAllocation::allocate(0).ok_or("out of DMA page-table frames")?;
    let range = page.range();
    let start = range.start() as u64;
    let end = range.end() as u64;
    if !capabilities.contains_physical_range(start, end) || end > u64::from(u32::MAX) {
        return Err("VT-d page-table frame is outside supported identity-mapped RAM");
    }
    unsafe { core::ptr::write_bytes(page.address() as *mut u8, 0, PAGE_SIZE) };
    Ok(page)
}

fn cache_line_size() -> Option<usize> {
    let cpuid = __cpuid(1);
    if cpuid.edx & (1 << 19) == 0 {
        return None;
    }
    let bytes = (((cpuid.ebx >> 8) & 0xff) * 8) as usize;
    (bytes.is_power_of_two() && bytes >= 16).then_some(bytes)
}

fn pci_device_id(function: Function) -> DeviceId {
    DeviceId::new(0, function.bus, function.device, function.function)
        .expect("PCI function has valid BDF")
}

fn source_id(device: DeviceId) -> u16 {
    (u16::from(device.bus()) << 8)
        | (u16::from(device.device()) << 3)
        | u16::from(device.function())
}

fn read_fault(register_base: usize, capabilities: &VtdCapabilities) -> Option<Fault> {
    if unsafe { mmio_read32(register_base, FSTS) } & FAULT_PENDING == 0 {
        return None;
    }
    for index in 0..capabilities.fault_register_count {
        let at = capabilities.fault_register_offset + index * 16;
        let low = unsafe { mmio_read64(register_base, at) };
        let high = unsafe { mmio_read64(register_base, at + 8) };
        if high & FAULT_PRESENT != 0 {
            return Some(Fault {
                source_id: high as u16,
                address: low & !0xfff,
                read: high & FAULT_READ != 0,
                reason: ((high >> 32) & 0xff) as u8,
            });
        }
    }
    None
}

fn clear_faults(register_base: usize, capabilities: &VtdCapabilities) {
    for index in 0..capabilities.fault_register_count {
        let high = capabilities.fault_register_offset + index * 16 + 8;
        if unsafe { mmio_read64(register_base, high) } & FAULT_PRESENT != 0 {
            unsafe { mmio_write64(register_base, high, FAULT_PRESENT) };
        }
    }
    unsafe { mmio_write32(register_base, FSTS, FAULT_PENDING | FAULT_OVERFLOW) };
}

fn wait_fault(
    register_base: usize,
    capabilities: &VtdCapabilities,
    device: DeviceId,
    iova: u64,
    read: bool,
) -> Result<Fault, &'static str> {
    let expected_source = source_id(device);
    let expected_address = iova & !(PAGE_SIZE as u64 - 1);
    for _ in 0..MAX_POLLS {
        if let Some(fault) = read_fault(register_base, capabilities) {
            clear_faults(register_base, capabilities);
            if fault.source_id == expected_source
                && fault.address == expected_address
                && fault.read == read
            {
                return Ok(fault);
            }
            crate::println!("Unexpected VT-d fault: {fault:?}");
            return Err("VT-d fault did not match the attempted DMA");
        }
        spin_loop();
    }
    Err("VT-d did not report the expected DMA fault")
}

fn edu_dma_read(bar: usize, source: u64, count: usize) -> Result<(), &'static str> {
    unsafe {
        mmio_write64(bar, EDU_DMA_SOURCE, source);
        mmio_write64(bar, EDU_DMA_DESTINATION, EDU_BUFFER);
        mmio_write64(bar, EDU_DMA_COUNT, count as u64);
        mmio_write32(bar, EDU_DMA_COMMAND, 1);
    }
    wait_edu_command(bar)
}

fn edu_dma_write(bar: usize, destination: u64, count: usize) -> Result<(), &'static str> {
    unsafe {
        mmio_write64(bar, EDU_DMA_SOURCE, EDU_BUFFER);
        mmio_write64(bar, EDU_DMA_DESTINATION, destination);
        mmio_write64(bar, EDU_DMA_COUNT, count as u64);
        mmio_write32(bar, EDU_DMA_COMMAND, 3);
    }
    wait_edu_command(bar)
}

fn wait_edu_command(bar: usize) -> Result<(), &'static str> {
    let start = Board::ticks();
    let timeout = Board::ticks_per_ms().saturating_mul(2000);
    for _ in 0..MAX_POLLS {
        if unsafe { mmio_read32(bar, EDU_DMA_COMMAND) } & EDU_DMA_BUSY == 0 {
            return Ok(());
        }
        if timeout != 0 && Board::ticks().wrapping_sub(start) > timeout {
            return Err("EDU DMA operation timed out");
        }
        spin_loop();
    }
    Err("EDU DMA operation exceeded its poll bound")
}

unsafe fn mmio_read32(base: usize, offset: usize) -> u32 {
    unsafe { read_volatile((base + offset) as *const u32) }
}

unsafe fn mmio_read64(base: usize, offset: usize) -> u64 {
    unsafe { read_volatile((base + offset) as *const u64) }
}

unsafe fn mmio_write32(base: usize, offset: usize, value: u32) {
    unsafe { write_volatile((base + offset) as *mut u32, value) };
}

unsafe fn mmio_write64(base: usize, offset: usize, value: u64) {
    unsafe { write_volatile((base + offset) as *mut u64, value) };
}
