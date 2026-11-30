//! What the kernel allocates for itself with, under the heap: page frames, and slab caches
//! of objects cut from them. The allocators are green-tea-kmem's; here is the kernel's one
//! instance of each.
//!
//! The page frames are the RAM after the kernel's last section, up to where the firmware
//! says the free RAM ends ([`Platform::free_ram_end`]): the device tree on riscv64 and
//! aarch64, PVH's memory map on q35, GRUB's on a PC. The allocator's table, a record per
//! frame, is in the region's first pages, which are never handed out.
//!
//! A [`KernelCache`] is a slab cache in a static, whose slabs are pages from here. Every
//! operation on the frames or on a cache runs with interrupts off, as the heap's do, and
//! none may be made from inside another: a constructor that allocated from a cache would
//! panic.

use crate::global::Global;
use crate::platform::{Board, Platform, TimerInterrupt};
use core::cell::UnsafeCell;
use core::hint::black_box;
use core::ops::Range;
use core::slice;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use green_tea_dma::DmaBufferOwner;
use green_tea_memory::PhysicalRange;

pub use green_tea_kmem::frames::{self, Frame, Frames};
pub use green_tea_kmem::slab::{self, Cache, Constructor, Destructor};
pub use green_tea_kmem::{PAGE, PageSource};

unsafe extern "C" {
    static __kernel_end: u8;
}

/// The region's end, once it has been asked of the board: 0 until then.
static END: AtomicUsize = AtomicUsize::new(0);

/// The region's addresses: from the kernel's end to the end of the free RAM, rounded down
/// to a page.
pub fn region() -> Range<usize> {
    // Through `black_box` for the reason in memory.rs: the symbol's address is another's.
    let start = black_box(&raw const __kernel_end as usize);
    let mut end = END.load(Relaxed);
    if end == 0 {
        end = Board::free_ram_end(start) & !(PAGE - 1);
        assert!(end > start, "no free RAM after the kernel, which ends at {start:#x}");
        END.store(end, Relaxed);
    }
    start..end
}

/// How many bytes of RAM the page allocator manages, from the kernel's end up.
pub fn region_bytes() -> usize {
    region().len()
}

/// How many page frames that is.
pub fn pages() -> usize {
    region_bytes() / PAGE
}

/// The pages at the start of the region that hold the table of frames.
pub fn table_pages() -> usize {
    (pages() * size_of::<Frame>()).div_ceil(PAGE)
}

struct Kmem(UnsafeCell<Option<Frames<'static>>>); // None until the first use

// SAFETY: one hart, and `locked` keeps interrupts off while anything touches the frames.
unsafe impl Sync for Kmem {}

static KMEM: Kmem = Kmem(UnsafeCell::new(None));

/// Set while `locked` is running.
static BUSY: Global<bool> = Global::new(false);

/// Make the allocator, on its first use: the table at the start of the region, and
/// everything after the table free.
#[cold]
fn start() -> Frames<'static> {
    let Range { start: base, end } = region();
    if let Some(ram_end) = Board::ram_end() {
        assert!(end <= ram_end, "the page frames end at {end:#x}, past the end of RAM at {ram_end:#x}");
    }
    let (pages, table_pages) = (pages(), table_pages());
    let table = base as *mut Frame;
    // SAFETY: linker.ld ends the kernel on a page, the firmware says the RAM after it is
    // there and free, and nothing else uses it. The table is written before a reference to
    // it is made.
    unsafe {
        (0..pages).for_each(|frame| table.add(frame).write(Frame::NEW));
        Frames::new(base, slice::from_raw_parts_mut(table, pages), table_pages)
    }
}

fn locked<R>(f: impl FnOnce(&mut Frames<'static>) -> R) -> R {
    Board::without_interrupts(|| {
        assert!(!BUSY.replace(true), "the page allocator was used from inside itself");
        // SAFETY: interrupts are off and BUSY was clear, so this is the only reference.
        let frames = unsafe { &mut *KMEM.0.get() }.get_or_insert_with(start);
        let result = f(frames);
        BUSY.set(false);
        result
    })
}

/// Run `f` on the kernel's page frames, with interrupts off. `f` must not use the frames
/// or a [`KernelCache`] itself.
pub fn with_frames<R>(f: impl FnOnce(&mut Frames<'static>) -> R) -> R {
    locked(f)
}

/// An allocated, contiguous block of page frames returned to the allocator on drop.
#[must_use = "dropping a frame allocation returns it to the allocator"]
pub struct FrameAllocation {
    base: usize,
    order: usize,
}

impl FrameAllocation {
    /// Allocate `2^order` contiguous pages from the kernel frame allocator.
    pub fn allocate(order: usize) -> Option<Self> {
        if order >= frames::ORDERS {
            return None;
        }
        let base = with_frames(|frames| frames.allocate(order))?;
        Some(Self { base, order })
    }

    pub fn address(&self) -> usize {
        self.base
    }

    pub fn range(&self) -> PhysicalRange {
        let pages = 1usize << self.order;
        PhysicalRange::new(self.base, pages * PAGE, PAGE).expect("frame block geometry is valid")
    }
}

impl Drop for FrameAllocation {
    fn drop(&mut self) {
        let freed = with_frames(|frames| frames.free(self.base));
        assert_eq!(freed, Ok(self.order), "frame allocator refused an owned block");
    }
}

// SAFETY: the unique frame block remains allocated while this value is live. `mem::forget`
// skips Drop, leaving the frames marked used and unavailable to the allocator.
unsafe impl DmaBufferOwner for FrameAllocation {
    fn range(&self) -> PhysicalRange {
        Self::range(self)
    }
}

/// A slab cache that can be a `static`, and takes its pages from the kernel's frames.
pub struct KernelCache(UnsafeCell<Cache>);

// SAFETY: as for `Kmem`: every use is inside `locked`.
unsafe impl Sync for KernelCache {}

impl KernelCache {
    /// A cache of objects of `size` bytes aligned to `align`. See [`Cache::new`].
    pub const fn new(
        name: &'static str,
        size: usize,
        align: usize,
        constructor: Option<Constructor>,
        destructor: Option<Destructor>,
    ) -> KernelCache {
        KernelCache(UnsafeCell::new(Cache::new(name, size, align, constructor, destructor)))
    }

    /// An object in its constructed state, or `None` if there is none to be had.
    pub fn allocate(&self) -> Option<usize> {
        // SAFETY: inside `locked`, so this is the only reference to the cache.
        locked(|frames| {
            // SAFETY: exclusive under `locked`; the kernel page allocator outlives this cache.
            unsafe { (&mut *self.0.get()).allocate(frames) }
        })
    }

    /// Take an object back, in its constructed state.
    ///
    /// # Safety
    /// `object` must have come from `allocate` on this cache. See [`Cache::free`].
    pub unsafe fn free(&self, object: usize) -> Result<(), slab::FreeError> {
        // SAFETY: as for `allocate`; the caller's promise is ours to the cache.
        locked(|_| unsafe { (*self.0.get()).free(object) })
    }

    /// Destroy the slabs that have no object allocated, and give their pages back.
    /// Returns how many there were.
    pub fn reap(&self) -> usize {
        // SAFETY: as for `allocate`.
        locked(|frames| {
            // SAFETY: exclusive under `locked`; the kernel page allocator outlives this cache.
            unsafe { (&mut *self.0.get()).reap(frames) }
        })
    }

    /// Look at the cache: its sizes, its counts.
    pub fn with<R>(&self, f: impl FnOnce(&Cache) -> R) -> R {
        // SAFETY: as for `allocate`.
        locked(|_| f(unsafe { &*self.0.get() }))
    }
}
