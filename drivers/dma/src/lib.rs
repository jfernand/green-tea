#![no_std]

pub mod intel;

use green_tea_memory::PhysicalRange;

pub const PAGE_SIZE: usize = 4096;
pub const MAX_MAPPINGS: usize = 32;

/// A PCI function's requester identity, before any platform-specific isolation-group check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceId {
    segment: u16,
    bus: u8,
    device: u8,
    function: u8,
}

impl DeviceId {
    pub const fn new(segment: u16, bus: u8, device: u8, function: u8) -> Result<Self, DmaError> {
        if device >= 32 || function >= 8 {
            return Err(DmaError::InvalidDevice);
        }
        Ok(Self {
            segment,
            bus,
            device,
            function,
        })
    }

    pub const fn segment(self) -> u16 {
        self.segment
    }

    pub const fn bus(self) -> u8 {
        self.bus
    }

    pub const fn device(self) -> u8 {
        self.device
    }

    pub const fn function(self) -> u8 {
        self.function
    }
}

/// Permissions granted to the device (not to a CPU process).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmaPermissions(u8);

impl DmaPermissions {
    pub const DEVICE_READ: Self = Self(1 << 0);
    pub const DEVICE_WRITE: Self = Self(1 << 1);
    pub const READ_WRITE: Self = Self(Self::DEVICE_READ.0 | Self::DEVICE_WRITE.0);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn valid(self) -> bool {
        self.0 != 0 && self.0 & !Self::READ_WRITE.0 == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DmaError {
    Unsupported,
    InvalidDevice,
    DeviceBusy,
    InvalidRange,
    MappingOverlap,
    Capacity,
    OutOfMemory,
    NotQuiesced,
    InvalidMapping,
    Backend,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MappingHandle(u64);

struct Mapping<O> {
    id: MappingHandle,
    iova: usize,
    owner: O,
}

/// A unique owner of an allocation that can be exposed to a DMA device.
///
/// # Safety
/// `range` must describe the entire, exclusively allocated backing range for as long as
/// `self` is alive. Dropping the owner may release that allocation to its allocator, so an
/// implementation must not release or reuse the range through any other path. Forgetting the
/// owner must keep the allocation unavailable for reuse indefinitely. This last guarantee is
/// required because a failed IOMMU revocation causes `DmaDomain` to intentionally forget the
/// owner rather than risk returning memory that a device may still access.
pub unsafe trait DmaBufferOwner {
    fn range(&self) -> PhysicalRange;
}

/// Architecture-specific enforcement for one device domain.
///
/// # Safety
/// Implementations must verify that the device is isolated from other devices or explicitly
/// reject assignment. A successful `attach` must leave the requester in a deny-by-default
/// domain with bus mastering disabled. A failed `attach` must leave the requester unable to
/// DMA and must not release partially installed tables while hardware can still reference
/// them. A successful `map` must install only the requested translation and complete the
/// required IOTLB invalidation before returning; a failed `map` must leave the requested
/// range inaccessible. `quiesce` must stop the device and drain all in-flight DMA before
/// returning. If `quiesce` fails, the caller must assume the device may still be active and
/// retain every mapped owner. A successful `unmap` must remove and invalidate the translation;
/// a failed `unmap` must leave the range mapped or inaccessible without releasing its owner,
/// and keep any potentially referenced tables allocated. A failed `resume` must leave the
/// device unable to issue DMA. `detach`
/// must prevent the requester from using the domain; if it fails, the backend must retain any
/// tables that hardware may still reference.
pub unsafe trait IommuBackend {
    type Domain: Copy;

    /// Attach only if the device's isolation group is known and exclusively owned.
    fn attach(&mut self, device: DeviceId) -> Result<Self::Domain, DmaError>;
    fn map(
        &mut self,
        domain: Self::Domain,
        iova: usize,
        physical: PhysicalRange,
        permissions: DmaPermissions,
    ) -> Result<(), DmaError>;
    fn quiesce(&mut self, domain: Self::Domain) -> Result<(), DmaError>;
    fn resume(&mut self, domain: Self::Domain) -> Result<(), DmaError>;
    fn unmap(&mut self, domain: Self::Domain, iova: usize, size: usize) -> Result<(), DmaError>;
    fn detach(&mut self, domain: Self::Domain) -> Result<(), DmaError>;
}

/// An exclusively assigned device with fixed-capacity, allocator-owned DMA buffers.
#[must_use = "a DMA domain must be explicitly quiesced and detached"]
pub struct DmaDomain<'backend, B: IommuBackend, O: DmaBufferOwner, const N: usize = MAX_MAPPINGS> {
    backend: &'backend mut B,
    device: DeviceId,
    domain: B::Domain,
    mappings: [Option<Mapping<O>>; N],
    next_id: u64,
    running: bool,
    closed: bool,
}

impl<'backend, B: IommuBackend, O: DmaBufferOwner, const N: usize> DmaDomain<'backend, B, O, N> {
    pub fn assign(backend: &'backend mut B, device: DeviceId) -> Result<Self, DmaError> {
        if N == 0 {
            return Err(DmaError::Capacity);
        }
        let domain = backend.attach(device)?;
        Ok(Self {
            backend,
            device,
            domain,
            mappings: core::array::from_fn(|_| None),
            next_id: 1,
            running: false,
            closed: false,
        })
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    /// Map an exclusively owned physical allocation while the device is stopped.
    pub fn map_buffer(
        &mut self,
        owner: O,
        iova: usize,
        permissions: DmaPermissions,
    ) -> Result<MappingHandle, (O, DmaError)> {
        if self.running {
            return Err((owner, DmaError::NotQuiesced));
        }
        let physical = owner.range();
        if !permissions.valid()
            || !physical
                .start()
                .is_multiple_of(PAGE_SIZE)
            || !physical
                .len()
                .is_multiple_of(PAGE_SIZE)
        {
            return Err((owner, DmaError::InvalidRange));
        }
        let iova_range = match PhysicalRange::new(iova, physical.len(), PAGE_SIZE) {
            Ok(range) => range,
            Err(_) => return Err((owner, DmaError::InvalidRange)),
        };
        if self
            .mappings
            .iter()
            .flatten()
            .any(|mapping| {
                let existing = PhysicalRange::new(
                    mapping.iova,
                    mapping
                        .owner
                        .range()
                        .len(),
                    PAGE_SIZE,
                )
                .expect("stored IOVA geometry was validated");
                existing.overlaps(iova_range)
                    || mapping
                        .owner
                        .range()
                        .overlaps(physical)
            })
        {
            return Err((owner, DmaError::MappingOverlap));
        }
        let Some(slot) = self
            .mappings
            .iter()
            .position(Option::is_none)
        else {
            return Err((owner, DmaError::Capacity));
        };
        let Some(next_id) = self
            .next_id
            .checked_add(1)
        else {
            return Err((owner, DmaError::Capacity));
        };
        let handle = MappingHandle(self.next_id);
        if let Err(error) = self
            .backend
            .map(self.domain, iova, physical, permissions)
        {
            return Err((owner, error));
        }
        self.mappings[slot] = Some(Mapping {
            id: handle,
            iova,
            owner,
        });
        self.next_id = next_id;
        Ok(handle)
    }

    pub fn resume(&mut self) -> Result<(), DmaError> {
        if self.running {
            return Ok(());
        }
        self.backend
            .resume(self.domain)?;
        self.running = true;
        Ok(())
    }

    /// Stop the device and wait until it has no outstanding DMA transactions.
    pub fn quiesce(&mut self) -> Result<(), DmaError> {
        if !self.running {
            return Ok(());
        }
        self.backend
            .quiesce(self.domain)?;
        self.running = false;
        Ok(())
    }

    /// Revoke one mapping after quiescence and return its allocation owner to the caller.
    pub fn unmap_buffer(&mut self, handle: MappingHandle) -> Result<O, DmaError> {
        if self.running {
            return Err(DmaError::NotQuiesced);
        }
        let Some(slot) = self
            .mappings
            .iter()
            .position(|mapping| {
                mapping
                    .as_ref()
                    .is_some_and(|m| m.id == handle)
            })
        else {
            return Err(DmaError::InvalidMapping);
        };
        let mapping = self.mappings[slot]
            .as_ref()
            .expect("located mapping");
        self.backend
            .unmap(
                self.domain,
                mapping.iova,
                mapping
                    .owner
                    .range()
                    .len(),
            )?;
        Ok(self.mappings[slot]
            .take()
            .expect("unmap retains mapping on failure")
            .owner)
    }

    /// Quiesce, revoke all mappings and detach the device. On failure, return the still-owned
    /// domain so the caller can retry; dropping that domain intentionally leaks mapped owners.
    pub fn teardown(mut self) -> Result<(), (Self, DmaError)> {
        if let Err(error) = self.quiesce() {
            return Err((self, error));
        }
        for slot in 0..N {
            if let Some(mapping) = self.mappings[slot].as_ref() {
                if let Err(error) = self
                    .backend
                    .unmap(
                        self.domain,
                        mapping.iova,
                        mapping
                            .owner
                            .range()
                            .len(),
                    )
                {
                    return Err((self, error));
                }
                self.mappings[slot].take();
            }
        }
        if let Err(error) = self
            .backend
            .detach(self.domain)
        {
            return Err((self, error));
        }
        self.closed = true;
        Ok(())
    }
}

impl<B: IommuBackend, O: DmaBufferOwner, const N: usize> Drop for DmaDomain<'_, B, O, N> {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if self.running
            && self
                .backend
                .quiesce(self.domain)
                .is_ok()
        {
            self.running = false;
        }
        if !self.running {
            let mut all_revoked = true;
            for slot in 0..N {
                let Some(mapping) = self.mappings[slot].as_ref() else {
                    continue;
                };
                if self
                    .backend
                    .unmap(
                        self.domain,
                        mapping.iova,
                        mapping
                            .owner
                            .range()
                            .len(),
                    )
                    .is_ok()
                {
                    self.mappings[slot].take();
                } else if let Some(mapping) = self.mappings[slot].take() {
                    all_revoked = false;
                    core::mem::forget(mapping.owner);
                }
            }
            if all_revoked
                && self
                    .mappings
                    .iter()
                    .all(Option::is_none)
            {
                let _ = self
                    .backend
                    .detach(self.domain);
            }
        } else {
            for mapping in &mut self.mappings {
                if let Some(mapping) = mapping.take() {
                    core::mem::forget(mapping.owner);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{
        DeviceId, DmaBufferOwner, DmaDomain, DmaError, DmaPermissions, IommuBackend, MappingHandle,
        PAGE_SIZE,
    };
    use green_tea_memory::PhysicalRange;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DEVICE: DeviceId = DeviceId {
        segment: 0,
        bus: 0,
        device: 2,
        function: 0,
    };
    const FIRST: usize = 0x1000_0000;
    const SECOND: usize = 0x1000_4000;

    struct TestOwner {
        range: PhysicalRange,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TestOwner {
        fn drop(&mut self) {
            self.drops
                .fetch_add(1, Ordering::SeqCst);
        }
    }

    // SAFETY: TestOwner models a unique allocator handle. Its Drop records allocation
    // release, while forgetting it leaves the test allocation reserved.
    unsafe impl DmaBufferOwner for TestOwner {
        fn range(&self) -> PhysicalRange {
            self.range
        }
    }

    fn tracked(base: usize) -> (TestOwner, Arc<AtomicUsize>) {
        let drops = Arc::new(AtomicUsize::new(0));
        (
            TestOwner {
                range: PhysicalRange::new(base, PAGE_SIZE, PAGE_SIZE).unwrap(),
                drops: drops.clone(),
            },
            drops,
        )
    }

    struct Fake {
        mappings: [(usize, PhysicalRange, DmaPermissions); 4],
        used: usize,
        attached: bool,
        running: bool,
        quiesces: usize,
        fail_attach: bool,
        fail_map: bool,
        fail_quiesce: bool,
        fail_resume: bool,
        fail_unmap: bool,
        fail_detach: bool,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                mappings: [(
                    0,
                    PhysicalRange::new(FIRST, PAGE_SIZE, PAGE_SIZE).unwrap(),
                    DmaPermissions::DEVICE_READ,
                ); 4],
                used: 0,
                attached: false,
                running: false,
                quiesces: 0,
                fail_attach: false,
                fail_map: false,
                fail_quiesce: false,
                fail_resume: false,
                fail_unmap: false,
                fail_detach: false,
            }
        }
    }

    // SAFETY: this fake records mappings in an array and has no device capable of DMA.
    unsafe impl IommuBackend for Fake {
        type Domain = u8;

        fn attach(&mut self, _: DeviceId) -> Result<Self::Domain, DmaError> {
            if self.fail_attach {
                return Err(DmaError::Backend);
            }
            if self.attached {
                return Err(DmaError::DeviceBusy);
            }
            self.attached = true;
            Ok(1)
        }

        fn map(
            &mut self,
            _: Self::Domain,
            iova: usize,
            physical: PhysicalRange,
            access: DmaPermissions,
        ) -> Result<(), DmaError> {
            if self.fail_map {
                return Err(DmaError::Backend);
            }
            if self.used
                == self
                    .mappings
                    .len()
            {
                return Err(DmaError::Capacity);
            }
            self.mappings[self.used] = (iova, physical, access);
            self.used += 1;
            Ok(())
        }

        fn quiesce(&mut self, _: Self::Domain) -> Result<(), DmaError> {
            if self.fail_quiesce {
                return Err(DmaError::Backend);
            }
            self.running = false;
            self.quiesces += 1;
            Ok(())
        }

        fn resume(&mut self, _: Self::Domain) -> Result<(), DmaError> {
            if self.fail_resume {
                return Err(DmaError::Backend);
            }
            self.running = true;
            Ok(())
        }

        fn unmap(&mut self, _: Self::Domain, iova: usize, _: usize) -> Result<(), DmaError> {
            if self.fail_unmap {
                return Err(DmaError::Backend);
            }
            let Some(index) = self.mappings[..self.used]
                .iter()
                .position(|entry| entry.0 == iova)
            else {
                return Err(DmaError::InvalidMapping);
            };
            self.mappings[index] = self.mappings[self.used - 1];
            self.used -= 1;
            Ok(())
        }

        fn detach(&mut self, _: Self::Domain) -> Result<(), DmaError> {
            if self.fail_detach {
                return Err(DmaError::Backend);
            }
            if self.running || self.used != 0 {
                return Err(DmaError::Backend);
            }
            self.attached = false;
            Ok(())
        }
    }

    fn owned(base: usize) -> TestOwner {
        tracked(base).0
    }

    fn domain(fake: &mut Fake) -> DmaDomain<'_, Fake, TestOwner, 4> {
        DmaDomain::assign(fake, DEVICE).unwrap()
    }

    #[test]
    fn device_ids_validate_pci_geometry() {
        assert!(DeviceId::new(0, 0, 31, 7).is_ok());
        assert_eq!(DeviceId::new(0, 0, 32, 0), Err(DmaError::InvalidDevice));
        assert_eq!(DeviceId::new(0, 0, 0, 8), Err(DmaError::InvalidDevice));
    }

    #[test]
    fn mappings_require_page_geometry_and_nonempty_permissions() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        let (owner, error) = domain
            .map_buffer(owned(FIRST), 0x3001, DmaPermissions::DEVICE_READ)
            .unwrap_err();
        assert_eq!(error, DmaError::InvalidRange);
        assert_eq!(
            owner
                .range()
                .start(),
            FIRST
        );
        let (owner, error) = domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions(0))
            .unwrap_err();
        assert_eq!(error, DmaError::InvalidRange);
        drop(owner);
    }

    #[test]
    fn iova_overlap_physical_overlap_and_capacity_are_rejected_before_backend_mapping() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        let first = domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        let (_, error) = domain
            .map_buffer(owned(SECOND), 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_err();
        assert_eq!(error, DmaError::MappingOverlap);
        let (_, error) = domain
            .map_buffer(owned(FIRST), 0x4000, DmaPermissions::DEVICE_READ)
            .unwrap_err();
        assert_eq!(error, DmaError::MappingOverlap);
        for index in 0..3 {
            domain
                .map_buffer(
                    owned(SECOND + index * PAGE_SIZE),
                    0x4000 + index * PAGE_SIZE,
                    DmaPermissions::DEVICE_READ,
                )
                .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        }
        let (_, error) = domain
            .map_buffer(
                owned(SECOND + 3 * PAGE_SIZE),
                0x7000,
                DmaPermissions::DEVICE_READ,
            )
            .unwrap_err();
        assert_eq!(error, DmaError::Capacity);
        assert_eq!(
            domain
                .backend
                .used,
            4
        );
        assert_eq!(first, MappingHandle(1));
    }

    #[test]
    fn attach_failure_does_not_create_a_domain() {
        let mut fake = Fake::new();
        fake.fail_attach = true;

        assert_eq!(
            DmaDomain::<_, TestOwner, 4>::assign(&mut fake, DEVICE).err(),
            Some(DmaError::Backend)
        );
        assert!(!fake.attached);
    }

    #[test]
    fn failed_map_returns_the_still_owned_allocation() {
        let mut fake = Fake::new();
        fake.fail_map = true;
        let (owner, drops) = tracked(FIRST);
        let mut domain = domain(&mut fake);
        let (owner, error) = domain
            .map_buffer(owner, 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_err();

        assert_eq!(error, DmaError::Backend);
        assert_eq!(
            owner
                .range()
                .start(),
            FIRST
        );
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            domain
                .backend
                .used,
            0
        );
        drop(owner);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_resume_does_not_mark_the_domain_running() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .backend
            .fail_resume = true;

        assert_eq!(domain.resume(), Err(DmaError::Backend));
        assert!(!domain.running);
        assert!(
            !domain
                .backend
                .running
        );
    }

    #[test]
    fn failed_detach_keeps_the_domain_attached_after_mappings_are_revoked() {
        let mut fake = Fake::new();
        let (owner, drops) = tracked(FIRST);
        let mut domain = domain(&mut fake);
        domain
            .map_buffer(owner, 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .backend
            .fail_detach = true;

        let (domain, error) = domain
            .teardown()
            .unwrap_err();

        assert_eq!(error, DmaError::Backend);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            domain
                .backend
                .attached
        );
        drop(domain);
        assert!(fake.attached);
    }

    #[test]
    fn mappings_can_be_revoked_only_after_quiescence() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        let handle = domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions::READ_WRITE)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .resume()
            .unwrap();
        assert_eq!(
            domain
                .unmap_buffer(handle)
                .err(),
            Some(DmaError::NotQuiesced)
        );
        domain
            .quiesce()
            .unwrap();
        assert_eq!(
            domain
                .unmap_buffer(handle)
                .unwrap()
                .range()
                .start(),
            FIRST
        );
        assert_eq!(
            domain
                .backend
                .used,
            0
        );
        assert_eq!(
            domain
                .backend
                .quiesces,
            1
        );
    }

    #[test]
    fn teardown_quiesces_revokes_and_detaches() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions::DEVICE_WRITE)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .resume()
            .unwrap();
        assert!(
            domain
                .teardown()
                .is_ok()
        );
        assert!(!fake.attached);
        assert_eq!(fake.used, 0);
        assert_eq!(fake.quiesces, 1);
    }

    #[test]
    fn failed_revoke_keeps_the_owned_mapping_for_retry() {
        let mut fake = Fake::new();
        let mut domain = domain(&mut fake);
        let handle = domain
            .map_buffer(owned(FIRST), 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .quiesce()
            .unwrap();
        domain
            .backend
            .fail_unmap = true;
        assert_eq!(
            domain
                .unmap_buffer(handle)
                .err(),
            Some(DmaError::Backend)
        );
        assert!(domain.mappings[0].is_some());
        domain
            .backend
            .fail_unmap = false;
        assert_eq!(
            domain
                .unmap_buffer(handle)
                .unwrap()
                .range()
                .start(),
            FIRST
        );
    }

    #[test]
    fn failed_unmap_leaks_the_real_owner_instead_of_releasing_its_allocation() {
        let mut fake = Fake::new();
        let (owner, drops) = tracked(FIRST);
        let mut domain = domain(&mut fake);
        domain
            .map_buffer(owner, 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .backend
            .fail_unmap = true;

        drop(domain);

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(fake.used, 1);
        assert!(fake.attached);
    }

    #[test]
    fn failed_quiescence_leaks_owners_while_the_device_may_still_be_running() {
        let mut fake = Fake::new();
        let (owner, drops) = tracked(FIRST);
        let mut domain = domain(&mut fake);
        domain
            .map_buffer(owner, 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        domain
            .resume()
            .unwrap();
        domain
            .backend
            .fail_quiesce = true;

        drop(domain);

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(fake.running);
        assert_eq!(fake.used, 1);
    }

    #[test]
    fn successful_unmap_returns_the_owner_without_releasing_its_allocation() {
        let mut fake = Fake::new();
        let (owner, drops) = tracked(FIRST);
        let mut domain = domain(&mut fake);
        let handle = domain
            .map_buffer(owner, 0x3000, DmaPermissions::DEVICE_READ)
            .unwrap_or_else(|(_, error)| panic!("map failed: {error:?}"));
        let owner = domain
            .unmap_buffer(handle)
            .unwrap();

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            owner
                .range()
                .start(),
            FIRST
        );
        drop(owner);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
