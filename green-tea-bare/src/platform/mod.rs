//! The machine-specific code, behind two traits.
//!
//! Each build targets exactly one machine, so nothing here is dynamic: [`Board`] names the
//! implementation for the target, and everything calls `Board::...`. What the traits buy
//! is a checked contract. Every board must provide all of [`Platform`], and code that
//! needs more says so in its bounds: green-tea-preempt requires
//! `Board: TimerInterrupt`, so building it for a board without timer interrupts fails
//! with "the trait `TimerInterrupt` is not implemented", not a pile of missing functions.
//!
//! Context switching itself (`Context`, `swap_context`) isn't here: it depends only on
//! the ISA and its calling convention, not on the machine, and lives in green-tea-arch.

#[cfg(not(feature = "board-pc"))]
mod qemu;
#[cfg(not(feature = "board-pc"))]
pub use qemu::Qemu;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "riscv64")]
mod riscv64;
#[cfg(target_arch = "x86_64")]
mod x86_64;

/// The board being built for: QEMU `virt` on riscv64 and aarch64, and on x86_64 QEMU's
/// `q35`, or a physical PC with the `board-pc` feature.
#[cfg(target_arch = "aarch64")]
pub use aarch64::AarchVirt as Board;
#[cfg(target_arch = "riscv64")]
pub use riscv64::RiscvVirt as Board;
#[cfg(all(target_arch = "x86_64", feature = "board-pc"))]
pub use x86_64::EcPort;
#[cfg(all(target_arch = "x86_64", feature = "board-pc"))]
pub use x86_64::InterruptCounts;
#[cfg(all(target_arch = "x86_64", feature = "board-pc"))]
pub use x86_64::UserI8042Lease;
#[cfg(all(target_arch = "x86_64", feature = "board-pc"))]
pub use x86_64::Pc as Board;
#[cfg(all(target_arch = "x86_64", not(feature = "board-pc")))]
pub use x86_64::Q35 as Board;
#[cfg(target_arch = "x86_64")]
pub use x86_64::{
    ProcessError, ProcessOutcome, USER_REGION_A, USER_REGION_B, UserProcess, X86TimerCapabilities, X86TimerMode,
    init_x86_timer, x86_apic_id, x86_timer_capabilities,
};

use crate::Framebuffer;
use crate::event::Event;
use green_tea_capabilities::{Capabilities, Capability};
use green_tea_virtio as virtio;

/// [`Platform::free_ram_end`] from the device tree at `at`: the end of the RAM `from` is
/// in, less the ranges the tree reserves, and less the tree itself if it is above `from`.
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
fn device_tree_free_ram_end(at: usize, from: usize) -> usize {
    // SAFETY: the board's promise that a tree is at `at`, which nothing has written over:
    // the page frames stop below it.
    let fdt = unsafe { green_tea_fdt::Fdt::from_addr(at) }.unwrap_or_else(|| panic!("no device tree at {at:#x}"));
    let end = fdt.free_end(from as u64).unwrap_or_else(|| panic!("{from:#x} isn't in free RAM, says the device tree")) as usize;
    if (from..end).contains(&at) { at } else { end }
}

#[cfg(all(feature = "board-pc", not(target_arch = "x86_64")))]
compile_error!("the board-pc feature is for x86_64");

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
compile_error!("green-tea-bare supports riscv64, aarch64 and x86_64 so far");

/// What every board provides. Its `_start` (in the same module, as global asm) has
/// already set up the boot stack, zeroed .bss and enabled the FPU when `kmain` runs.
pub trait Platform {
    /// The architecture, for the boot banner.
    const NAME: &'static str;

    /// Guarantees implemented by this board backend, not merely present in its hardware.
    const CAPABILITIES: Capabilities;

    /// Whether touching a task stack's guard page faults (see [`crate::stack`]). That
    /// needs paging; boards without it run with the MMU off, or with a plain identity map.
    const GUARD_PAGES: bool = Self::CAPABILITIES.supports(Capability::GuardPages);

    /// Whether the heap's pages start out unmapped, and the fault handler maps each one the
    /// first time it is touched (see [`crate::pages`]). That needs paging, and a fault
    /// handler that returns to the code it interrupted.
    const DEMAND_PAGING: bool = Self::CAPABILITIES.supports(Capability::DemandPaging);

    /// Map or unmap the 4 KiB page of the heap at `page`, and forget any translation of it
    /// the CPU has cached. Returns whether the page was mapped before. A board without
    /// `DEMAND_PAGING` has every page mapped, always.
    fn set_mapped(page: usize, mapped: bool) -> bool {
        let _ = (page, mapped);
        true
    }

    /// Whether the page of the heap at `page` is mapped.
    fn is_mapped(page: usize) -> bool {
        let _ = page;
        true
    }

    /// The page table's entries for `addr`, root first: see [`crate::pages::walk`].
    fn walk(addr: usize) -> [Option<crate::pages::Step>; 4] {
        let _ = addr;
        [None; 4]
    }

    /// Bring up what the other functions need (e.g. start x86_64's HPET). Call once, first.
    fn init();

    /// Write a byte to the serial console, waiting for room.
    fn putc(byte: u8);

    /// The next byte received on the serial console, if one has arrived. Polled: nothing
    /// interrupts when a byte comes in.
    fn getc() -> Option<u8>;

    /// A free-running counter, never reset.
    fn ticks() -> u64;
    fn ticks_per_ms() -> u64;

    /// Stop for good.
    fn halt() -> !;

    /// The number of the CPU running this code: 0 for the one that booted, then 1, 2 and so
    /// on for each one started with `start_cpu`. A board that can't start another has CPU 0.
    fn cpu() -> usize {
        0
    }

    /// Start CPU `cpu` (1 or more) on the stack whose top is `stack_top`. The new CPU sets
    /// itself up as `_start` and `init` set up the first, and calls [`crate::cpus::enter`].
    /// An error if the board has no such CPU, or doesn't know how to start one.
    fn start_cpu(_cpu: usize, _stack_top: usize) -> Result<(), &'static str> {
        Err("this board can't start another CPU")
    }

    /// Turn on the display and return it. An error if the board has none it can use.
    fn display() -> Result<Framebuffer, &'static str>;

    /// Put the name of the test this boot should run in `name`, and return its length: 0
    /// for none, which means the kernel's demo.
    fn test_name(name: &mut [u8]) -> usize;

    /// The first address past the machine's RAM, on a board where an access beyond it
    /// would go unnoticed. On the others it faults, and the fault handler reports it.
    fn ram_end() -> Option<usize> {
        None
    }

    /// Where the free RAM from `from` up ends: the end of the RAM that `from` is in, as the
    /// firmware describes it, or the start of the first thing the firmware keeps above
    /// `from` in that RAM, whichever is lower. The page frames run from the kernel's end to
    /// here (see [`crate::kmem`]). Panics if the firmware's description can't be read, or
    /// `from` isn't in free RAM.
    fn free_ram_end(from: usize) -> usize;

    /// What's signalled when console input may have arrived, on a board where input raises
    /// interrupts. `None` means the console has to be polled.
    fn input_event() -> Option<&'static Event> {
        None
    }

    /// Take one raw set-1 keyboard byte from an explicitly claimed user-driver broker.
    /// `None` means the bounded queue is empty; unsupported or unclaimed access is an error.
    fn user_i8042_byte() -> Result<Option<u8>, &'static str> {
        Err("this board has no user i8042 broker")
    }

    /// Stop until an interrupt has been handled. Called by the scheduler, with interrupts
    /// off, when every task is waiting for an [`Event`]. Interrupts are off again after.
    fn wait_for_interrupt() {
        core::hint::spin_loop();
    }
}

/// A board with virtio devices. Code that needs a disk says so with this bound, so it
/// doesn't build for a board without one.
pub trait VirtioBus: Platform {
    /// Call `f` with every virtio device on the board: in `virt`'s virtio-mmio slots on
    /// riscv64 and aarch64, on the PCI bus on x86_64. An error if one is there that the
    /// driver can't use (a legacy virtio-mmio device).
    fn for_each_virtio(f: impl FnMut(virtio::Device)) -> Result<(), &'static str>;

    /// The first virtio device with id `id` (e.g. [`virtio::ID_BLOCK`]).
    fn find_virtio(id: u32) -> Result<Option<virtio::AnyTransport>, &'static str> {
        let mut found = None;
        Self::for_each_virtio(|device| {
            if found.is_none() && device.id == id {
                found = Some(device.transport);
            }
        })?;
        Ok(found)
    }
}

/// A board that can interrupt the running code when a deadline passes: what preemption
/// needs. Every board implements it.
///
/// Interrupt handlers run with interrupts off, on the stack of whatever they interrupted,
/// and with every register of the interrupted code saved, so a handler may switch to
/// another task and come back much later.
pub trait TimerInterrupt: Platform {
    /// Enable the timer interrupt at its source (`init` installed the trap handler), so that
    /// `on_tick` runs once every time a deadline set with `set_deadline` passes, while
    /// interrupts are on. Interrupts stay off until `interrupts_on`.
    fn init_timer(on_tick: fn());

    /// Fire one tick when `ticks()` reaches `deadline`, replacing any earlier deadline. A
    /// pending tick is cleared. `u64::MAX` means never.
    fn set_deadline(deadline: u64);

    /// Turn interrupts on for this CPU.
    fn interrupts_on();

    /// Turn interrupts off, returning whether they were on.
    fn interrupts_off() -> bool;

    /// Put interrupts back the way `interrupts_off` found them.
    fn restore_interrupts(were_on: bool) {
        if were_on {
            Self::interrupts_on();
        }
    }

    /// Run `f` with interrupts off: a critical section, on a single CPU.
    fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
        let were_on = Self::interrupts_off();
        let result = f();
        Self::restore_interrupts(were_on);
        result
    }
}
