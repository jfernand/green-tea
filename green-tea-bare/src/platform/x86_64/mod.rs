//! What the x86_64 boards share: the 32-bit entry that builds an identity map and enters
//! long mode, waking other CPUs, interrupts, the local APIC timer, and paging. Each board
//! says how it was booted and where its devices are: `q35` is QEMU's machine, and `pc` a
//! physical one booted by GRUB.
//!
//! `_start` is entered in 32-bit protected mode with paging off. It does what a bootloader
//! would: identity-map the first 4 GiB with 2 MiB pages, turn on long mode, and far-jump
//! into 64-bit code.
//!
//! The x86_64-unknown-none target is soft-float (no SSE), so nothing needs enabling for
//! floating point, and neither swap_context nor the interrupt entry has float registers to
//! save.
//!
//! Other CPUs: with `-smp 4` the machine has four, and the firmware leaves all but the
//! first waiting. `start_cpu` wakes one with two messages from the local APIC, INIT and
//! STARTUP. A woken CPU begins in 16-bit real mode, at an address below 1 MiB that the
//! STARTUP message names, so `start_cpu` first copies a few instructions there
//! (`ap_trampoline`) that bring the CPU to 32-bit mode and jump to `ap_start32`, which
//! repeats what `_start` does. A CPU's number is its local APIC's id.
//!
//! Interrupts: `init` loads an IDT (and the GDT and TSS it needs), and masks the legacy
//! PIC. The local APIC timer uses one-shot countdown by default, calibrated against the
//! board clock; the PC board can instead use TSC-deadline mode when the CPU supports it and
//! its invariant TSC is the platform clock.
//!
//! Guard pages: `init` also maps the task stack pool with 4 KiB pages, leaving out the
//! guard pages. Exceptions run on a stack of their own (IST1 in the TSS), since a stack
//! overflow faults with the task's stack pointer in a guard page.
//!
//! Demand paging: `init` maps the 2 MiB pages the heap is in with 4 KiB pages too, and
//! leaves every page of the heap out. A page fault there maps the page
//! (`crate::pages::fault`), and the exception stub returns to the instruction that faulted.

use super::{Board, Platform, TimerInterrupt};
use crate::Global;
use crate::{pages, stack};
use core::arch::{asm, global_asm};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use green_tea_io::port::outb;

mod timer_caps;
pub use timer_caps::{X86TimerCapabilities, X86TimerMode};
mod user;
pub use user::{ProcessError, ProcessOutcome, USER_REGION_A, USER_REGION_B, UserProcess};

#[cfg(feature = "board-pc")]
mod pc;
#[cfg(feature = "board-pc")]
mod vtd;
#[cfg(not(feature = "board-pc"))]
mod q35;
#[cfg(feature = "board-pc")]
pub use pc::{EcPort, InterruptCounts, Pc, UserI8042Lease};
#[cfg(not(feature = "board-pc"))]
pub use q35::Q35;

global_asm!(
    r#"
    .section .text.entry, "ax"
    .code32
    .globl _start
_start:
    cli
    cld
    # What a Multiboot2 loader passes. Kept before anything else uses the registers.
    mov %eax, green_tea_boot_magic
    mov %ebx, green_tea_boot_info

    # Zero .bss (the framebuffer, the statics and the page tables below).
    mov $__bss_start, %edi
    mov $__bss_end, %ecx
    sub %edi, %ecx
    shr $2, %ecx
    xor %eax, %eax
    rep stosl

    # PML4[0] -> PDPT; PDPT[0..4] -> four page directories; each directory entry maps a
    # 2 MiB page (0x83 = present | writable | page size). 2048 of them cover 4 GiB: RAM,
    # and the HPET at 0xfed00000.
    mov $boot_pdpt, %eax
    or $0x3, %eax
    mov %eax, boot_pml4
    mov $boot_pds, %eax
    or $0x3, %eax
    xor %ecx, %ecx
1:  mov %eax, boot_pdpt(,%ecx,8)
    add $0x1000, %eax
    inc %ecx
    cmp $4, %ecx
    jne 1b
    mov $0x83, %eax
    xor %ecx, %ecx
2:  mov %eax, boot_pds(,%ecx,8)
    add $0x200000, %eax
    inc %ecx
    cmp $2048, %ecx
    jne 2b

    mov %cr4, %eax
    or $(1 << 5), %eax          # PAE
    mov %eax, %cr4
    mov $boot_pml4, %eax
    mov %eax, %cr3
    mov $0xC0000080, %ecx       # EFER
    rdmsr
    or $(1 << 8), %eax          # LME: long mode enable
    wrmsr
    mov %cr0, %eax
    or $0x80000001, %eax        # PG | PE: paging on, and with LME that means long mode
    mov %eax, %cr0
    lgdt boot_gdt_ptr
    ljmp $0x08, $boot_start64   # reload CS with the 64-bit code segment

    .code64
boot_start64:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    xor %ax, %ax
    mov %ax, %fs
    mov %ax, %gs
    mov $__stack_top, %rsp
    call kmain
3:  hlt
    jmp 3b

    # A CPU woken by `start_cpu` arrives here from `ap_trampoline`, in 32-bit protected
    # mode with paging off, as `_start` was entered. The page tables are already built.
    .code32
ap_start32:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    mov %cr4, %eax
    or $(1 << 5), %eax          # PAE
    mov %eax, %cr4
    mov $boot_pml4, %eax
    mov %eax, %cr3
    mov $0xC0000080, %ecx       # EFER
    rdmsr
    or $(1 << 8), %eax          # LME
    wrmsr
    mov %cr0, %eax
    or $0x80000001, %eax        # PG | PE
    mov %eax, %cr0
    lgdt boot_gdt_ptr
    ljmp $0x08, $ap_start64

    .code64
ap_start64:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    xor %ax, %ax
    mov %ax, %fs
    mov %ax, %gs
    mov green_tea_ap_stack, %rsp
    call green_tea_secondary    # doesn't return
4:  hlt
    jmp 4b

    # What `start_cpu` copies to 0x8000, where a woken CPU starts, in real mode: load a GDT
    # with a 32-bit code segment, turn on protected mode, and jump out of the copy. The
    # code runs at 0x8000 and not where it is linked, so its addresses are worked out here.
    .section .rodata.ap_trampoline, "a"
    .code16
    .globl ap_trampoline
    .globl ap_trampoline_end
ap_trampoline:
    cli
    cld
    xor %ax, %ax
    mov %ax, %ds
    lgdtl 0x8000 + (ap_gdt_ptr - ap_trampoline)
    mov %cr0, %eax
    or $1, %eax                 # PE
    mov %eax, %cr0
    ljmpl $0x08, $ap_start32
    .balign 8
ap_gdt:
    .quad 0
    .quad 0x00cf9a000000ffff    # 0x08: 32-bit code
    .quad 0x00cf92000000ffff    # 0x10: data
ap_gdt_end:
ap_gdt_ptr:
    .word ap_gdt_end - ap_gdt - 1
    .long 0x8000 + (ap_gdt - ap_trampoline)
ap_trampoline_end:
    .code64

    .section .rodata.boot_gdt, "a"
    .balign 8
boot_gdt:
    .quad 0
    .quad 0x00af9a000000ffff    # 0x08: 64-bit code
    .quad 0x00cf92000000ffff    # 0x10: data
boot_gdt_end:
boot_gdt_ptr:
    .word boot_gdt_end - boot_gdt - 1
    .long boot_gdt

    .section .bss.boot_page_tables, "aw", @nobits
    .balign 4096
    .globl boot_pml4            # paging::map_high adds to it
    .globl boot_pds             # paging::enable_guard_pages edits one entry
boot_pml4: .skip 4096
boot_pdpt: .skip 4096
boot_pds:  .skip 4 * 4096
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static ap_trampoline: u8;
    static ap_trampoline_end: u8;
}

/// What the boot loader left in eax and ebx. In .data, since `_start` stores them before
/// it clears .bss.
#[unsafe(no_mangle)]
#[used]
#[unsafe(link_section = ".data")]
static mut green_tea_boot_magic: u32 = 0;
#[unsafe(no_mangle)]
#[used]
#[unsafe(link_section = ".data")]
static mut green_tea_boot_info: u32 = 0;

/// Where the trampoline is copied: a page of ordinary memory below 1 MiB that nothing
/// else of ours uses.
const AP_TRAMPOLINE: usize = 0x8000;

/// The top of the stack of the CPU being started, which `ap_start64` loads. One CPU is
/// started at a time.
#[unsafe(no_mangle)]
static mut green_tea_ap_stack: u64 = 0;

/// A started CPU's first Rust: the interrupt tables of the boot CPU, then the code every
/// CPU shares.
#[unsafe(no_mangle)]
extern "C" fn green_tea_secondary() -> ! {
    join_x2apic();
    let cpu = Board::cpu();
    traps::join(cpu);
    crate::cpus::enter(cpu)
}

// ---- Traps ----------------------------------------------------------------------------

/// The local APIC's timer interrupt. 0x20..0x30 is where `init` moves the (masked) PIC.
const TIMER_VECTOR: usize = 0x30;
/// What the local APIC raises when an interrupt it was about to deliver goes away.
const SPURIOUS_VECTOR: usize = 0xff;
const RFLAGS_IF: u64 = 1 << 9; // interrupts on
const PAGE_FAULT: u64 = 14;
/// The bit of a page fault's error code that says the page was present: the fault is for
/// what was done to it, not for want of a mapping.
const PAGE_FAULT_PRESENT: u64 = 1 << 0;

/// What an exception stub leaves on the fault stack: the registers of the code that
/// faulted (r15 first: the last one pushed), the vector and error code (0 for exceptions
/// without one), then what the CPU pushed.
#[repr(C)]
struct ExceptionFrame {
    _registers: [u64; 15],
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

global_asm!(
    r#"
    .section .text, "ax"

    # Exceptions 0-31: push the vector (after a dummy error code, for those without one),
    # so that one handler can tell them apart. They run on IST1, the fault stack.
    .irp n, 0,1,2,3,4,5,6,7,9,15,16,18,19,20,22,23,24,25,26,27,28,31
green_tea_exception_\n:
    push $0
    push $\n
    jmp green_tea_exception_common
    .endr
    .irp n, 8,10,11,12,13,14,17,21,29,30
green_tea_exception_\n:
    push $\n
    jmp green_tea_exception_common
    .endr

    # Every register is saved, as for the timer: the handler returns if it has dealt with
    # the fault (a page of the heap, now mapped), and then iretq runs the faulting
    # instruction again. One fault at a time on each CPU: a fault in the handler would
    # start again at the top of its IST1.
green_tea_exception_common:
    .irp r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    push %\r
    .endr
    cld
    mov %rsp, %rdi              # the ExceptionFrame
    mov %rsp, %rbx              # callee-saved: still there after the call
    and $-16, %rsp              # the SysV ABI's alignment, for the call
    call green_tea_fault
    mov %rbx, %rsp
    .irp r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    pop %\r
    .endr
    add $16, %rsp               # the vector and the error code
    iretq

    # A user-callable, bounded syscall entry at vector 0x80. The saved frame has the same
    # layout as an exception frame, including the user RSP and SS pushed on the ring change.
    .globl green_tea_syscall_entry
green_tea_syscall_entry:
    push $0
    push $128
    .irp r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    push %\r
    .endr
    cld
    mov %rsp, %rdi
    mov %rsp, %rbx
    and $-16, %rsp
    call green_tea_syscall
    mov %rbx, %rsp
    .irp r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    pop %\r
    .endr
    add $16, %rsp
    iretq

    # The timer interrupt, on the interrupted task's stack. In 64-bit mode the CPU aligns
    # rsp to 16 before pushing its 5-word frame; 15 more words keep it aligned for the
    # call. Every register is saved, not just the caller-saved ones that an ordinary call
    # would clobber: the handler may switch tasks. (No red zone to skip: the target
    # disables it, so code may be interrupted with nothing live below rsp.)
    .globl green_tea_timer_entry
green_tea_timer_entry:
    .irp r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    push %\r
    .endr
    call green_tea_timer        # may switch tasks, and return here much later
    .irp r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    pop %\r
    .endr
    iretq                       # restores rflags, and with it IF: interrupts back on

    # A device's interrupt, saved the same way, with its vector as the handler's argument.
    .irp v, 49,50,51
    .globl green_tea_device_\v
green_tea_device_\v:
    .irp r, rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    push %\r
    .endr
    mov $\v, %edi
    call green_tea_device
    .irp r, r15,r14,r13,r12,r11,r10,r9,r8,rbp,rdi,rsi,rdx,rcx,rbx,rax
    pop %\r
    .endr
    iretq
    .endr

    # Needs neither an EOI nor anything else.
    .globl green_tea_spurious_entry
green_tea_spurious_entry:
    iretq

    .section .rodata, "a"
    .balign 8
    .globl green_tea_exception_stubs
green_tea_exception_stubs:
    .irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    .quad green_tea_exception_\n
    .endr
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static green_tea_exception_stubs: [u64; 32];
    fn green_tea_syscall_entry();
    fn green_tea_timer_entry();
    fn green_tea_spurious_entry();
    fn green_tea_device_49();
    fn green_tea_device_50();
    fn green_tea_device_51();
}

/// The GDT, the TSS and the IDT: what the CPU needs to take an interrupt in long mode.
mod traps {
    use super::{SPURIOUS_VECTOR, TIMER_VECTOR, outb};
    use crate::cpus::MAX;
    use core::arch::asm;

    const GDT_ENTRIES: usize = 5 + 2 * MAX;

    /// The boot GDT's segments at the same selectors (so the loaded ones stay valid), plus
    /// user data/code segments, then a TSS for each CPU from 0x28 on (two entries long).
    static mut GDT: [u64; GDT_ENTRIES] = {
        let mut gdt = [0; GDT_ENTRIES];
        gdt[1] = 0x00af9a000000ffff;
        gdt[2] = 0x00cf92000000ffff;
        gdt[3] = 0x00cff2000000ffff;
        gdt[4] = 0x00affa000000ffff;
        gdt
    };
    const CODE: u16 = 0x08;

    /// The selector of CPU `cpu`'s TSS.
    const fn tss_selector(cpu: usize) -> u16 {
        0x28 + 16 * cpu as u16
    }

    /// In long mode the TSS holds no task state, only stack pointers. `ist[0]` (IST1) is
    /// where exceptions run.
    #[repr(C, packed)]
    struct Tss {
        _reserved0: u32,
        rsp: [u64; 3],
        _reserved1: u64,
        ist: [u64; 7],
        _reserved2: u64,
        _reserved3: u16,
        iomap_base: u16,
    }

    const _: () = assert!(size_of::<Tss>() == 104);

    /// One for each CPU, since each has a fault stack of its own.
    static mut TSS: [Tss; MAX] = [const {
        Tss {
            _reserved0: 0,
            rsp: [0; 3],
            _reserved1: 0,
            ist: [0; 7],
            _reserved2: 0,
            _reserved3: 0,
            iomap_base: size_of::<Tss>() as u16, // past the end: no I/O permission bitmap
        }
    }; MAX];

    #[repr(C, align(16))]
    struct FaultStack([u8; 16384]);
    static mut FAULT_STACKS: [FaultStack; MAX] = [const { FaultStack([0; 16384]) }; MAX];

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Gate {
        offset_low: u16,
        selector: u16,
        ist: u8,
        attributes: u8,
        offset_mid: u16,
        offset_high: u32,
        _reserved: u32,
    }

    impl Gate {
        const MISSING: Gate = Gate::new(0, 0, 0);

        /// An interrupt gate (one that turns interrupts off on the way in), for ring 0.
        const fn new(handler: u64, ist: u8, attributes: u8) -> Gate {
            Gate {
                offset_low: handler as u16,
                selector: CODE,
                ist,
                attributes,
                offset_mid: (handler >> 16) as u16,
                offset_high: (handler >> 32) as u32,
                _reserved: 0,
            }
        }

        fn to(handler: u64, ist: u8) -> Gate {
            const PRESENT_INTERRUPT_GATE: u8 = 0x8e;
            Gate::new(handler, ist, PRESENT_INTERRUPT_GATE)
        }

        fn to_user(handler: u64) -> Gate {
            const USER_INTERRUPT_GATE: u8 = 0xee;
            Gate::new(handler, 0, USER_INTERRUPT_GATE)
        }
    }

    /// A vector without a gate raises a #NP (vector 11), whose error code names it.
    static mut IDT: [Gate; 256] = [Gate::MISSING; 256];

    #[repr(C, packed)]
    struct Pointer {
        limit: u16,
        base: u64,
    }

    /// Load the tables `init` built into a CPU started after the boot CPU, with the TSS
    /// that has its own fault stack.
    pub fn join(cpu: usize) {
        assert!(cpu < MAX);
        // SAFETY: `init` finished before any other CPU was started, and CPUs are started
        // one at a time.
        unsafe {
            let (gdt, idt) = (&raw mut GDT, &raw const IDT);
            let pointer = Pointer {
                limit: size_of::<[u64; GDT_ENTRIES]>() as u16 - 1,
                base: gdt as u64,
            };
            asm!("lgdt [{}]", in(reg) &raw const pointer, options(readonly, nostack));
            asm!("ltr {:x}", in(reg) tss_selector(cpu), options(nostack));
            let pointer = Pointer {
                limit: size_of::<[Gate; 256]>() as u16 - 1,
                base: idt as u64,
            };
            asm!("lidt [{}]", in(reg) &raw const pointer, options(readonly, nostack));
        }
    }

    pub fn kernel_stack(cpu: usize) -> usize {
        assert!(cpu < MAX);
        // SAFETY: the boot CPU owns this TSS entry while a process is active; use an
        // unaligned access because the architectural TSS layout is packed.
        unsafe {
            let tss = (&raw const TSS).cast::<Tss>().add(cpu);
            core::ptr::addr_of!((*tss).rsp[0]).read_unaligned() as usize
        }
    }

    pub fn set_kernel_stack(cpu: usize, top: usize) {
        assert!(cpu < MAX && (top == 0 || top.is_multiple_of(16)));
        // SAFETY: user processes run only on the boot CPU and update its TSS with
        // interrupts disabled; use an unaligned access for the packed TSS field.
        unsafe {
            let tss = (&raw mut TSS).cast::<Tss>().add(cpu);
            core::ptr::addr_of_mut!((*tss).rsp[0]).write_unaligned(top as u64);
        }
    }

    pub fn init() {
        // Only ever touched here, with interrupts off: no other references exist.
        unsafe {
            let (gdt, tss, idt) = (&raw mut GDT, &raw mut TSS, &raw mut IDT);
            for cpu in 0..MAX {
                let stack = (&raw const FAULT_STACKS)
                    .cast::<FaultStack>()
                    .add(cpu);
                (*tss)[cpu].ist[0] = stack as u64 + size_of::<FaultStack>() as u64;

                let base = &raw const (*tss)[cpu] as u64;
                let limit = size_of::<Tss>() as u64 - 1;
                const PRESENT_AVAILABLE_TSS: u64 = 0x89;
                (*gdt)[5 + 2 * cpu] = (limit & 0xffff)
                    | (base & 0xff_ffff) << 16
                    | PRESENT_AVAILABLE_TSS << 40
                    | (limit >> 16 & 0xf) << 48
                    | (base >> 24 & 0xff) << 56;
                (*gdt)[6 + 2 * cpu] = base >> 32;
            }
            let pointer = Pointer {
                limit: size_of::<[u64; GDT_ENTRIES]>() as u16 - 1,
                base: gdt as u64,
            };
            asm!("lgdt [{}]", in(reg) &raw const pointer, options(readonly, nostack));
            asm!("ltr {:x}", in(reg) tss_selector(0), options(nostack));

            for (vector, &stub) in super::green_tea_exception_stubs
                .iter()
                .enumerate()
            {
                (*idt)[vector] = Gate::to(stub, 1);
            }
            (*idt)[TIMER_VECTOR] = Gate::to(super::green_tea_timer_entry as *const () as u64, 0);
            (*idt)[0x80] = Gate::to_user(super::green_tea_syscall_entry as *const () as u64);
            (*idt)[SPURIOUS_VECTOR] =
                Gate::to(super::green_tea_spurious_entry as *const () as u64, 0);
            (*idt)[49] = Gate::to(super::green_tea_device_49 as *const () as u64, 0);
            (*idt)[50] = Gate::to(super::green_tea_device_50 as *const () as u64, 0);
            (*idt)[51] = Gate::to(super::green_tea_device_51 as *const () as u64, 0);
            let pointer = Pointer {
                limit: size_of::<[Gate; 256]>() as u16 - 1,
                base: idt as u64,
            };
            asm!("lidt [{}]", in(reg) &raw const pointer, options(readonly, nostack));

            // The 8259 PIC, which the firmware left delivering IRQ 0-15 at vectors 8-15,
            // where they'd look like exceptions: move them to 0x20..0x30, and mask them all.
            for (port, byte) in [
                (0x20, 0x11),
                (0xa0, 0x11), // ICW1: initialize, expect ICW4
                (0x21, 0x20),
                (0xa1, 0x28), // ICW2: vector bases
                (0x21, 0x04),
                (0xa1, 0x02), // ICW3: the second PIC hangs off IRQ 2
                (0x21, 0x01),
                (0xa1, 0x01), // ICW4: 8086 mode
                (0x21, 0xff),
                (0xa1, 0xff), // mask every IRQ
            ] {
                outb(port, byte);
            }
        }
    }
}

/// Called by an exception stub, on the fault stack. Returns if the fault was for a page
/// of the heap that wasn't mapped, and now is.
#[unsafe(no_mangle)]
extern "C" fn green_tea_fault(frame: &ExceptionFrame) {
    let cr2: usize; // a page fault's address
    unsafe { asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack)) };
    if frame.cs & 3 == 3 {
        user::fault(frame.vector, frame.error, cr2);
    }
    if frame.vector == PAGE_FAULT && frame.error & PAGE_FAULT_PRESENT == 0 && pages::fault(cr2) {
        return;
    }
    if frame.vector == PAGE_FAULT && stack::guard_slot(cr2).is_some() {
        stack::overflowed(cr2);
    }
    let ExceptionFrame {
        vector,
        error,
        rip,
        rsp,
        ..
    } = *frame;
    panic!(
        "unexpected exception {vector} (error {error:#x}): rip {rip:#x}, rsp {rsp:#x}, cr2 {cr2:#x}"
    );
}

#[unsafe(no_mangle)]
extern "C" fn green_tea_syscall(frame: &mut ExceptionFrame) {
    assert_eq!(frame.vector, 0x80, "unexpected user syscall vector");
    assert_eq!(frame.cs & 3, 3, "syscall entry is only for ring 3");
    user::syscall(frame);
}

// ---- The local APIC timer --------------------------------------------------------------

/// Wake the CPU whose local APIC has id `apic_id`: INIT, then STARTUP. Neither message is
/// answered, so the board must know the CPU exists. It arrives in `ap_trampoline`, and
/// goes on with `stack_top` as its stack.
fn wake_cpu(apic_id: u32, stack_top: usize) {
    const APIC_ENABLE: u32 = 1 << 8;
    const INIT: u32 = 0x4500;
    const STARTUP: u32 = 0x4600;
    // SAFETY: the page at 0x8000 is free memory, mapped by `_start`; the previous CPU
    // started has left the trampoline and loaded its stack, since `cpus::start_all`
    // waits for each CPU before it starts the next.
    unsafe {
        let (start, end) = (&raw const ap_trampoline, &raw const ap_trampoline_end);
        core::ptr::copy_nonoverlapping(
            start,
            AP_TRAMPOLINE as *mut u8,
            end as usize - start as usize,
        );
        green_tea_ap_stack = stack_top as u64;
    }
    lapic_write(LAPIC_SPURIOUS, APIC_ENABLE | SPURIOUS_VECTOR as u32);
    send_ipi(apic_id, INIT);
    crate::delay_ms(10);
    // Twice, as Intel's startup sequence says: a CPU that took the first ignores the second.
    let startup = STARTUP | (AP_TRAMPOLINE >> 12) as u32; // the page to start at
    send_ipi(apic_id, startup);
    crate::delay_ms(1);
    send_ipi(apic_id, startup);
}

/// Where the local APIC's registers are in xAPIC mode: this, unless the firmware says
/// otherwise (`set_lapic_base`).
static LAPIC: AtomicUsize = AtomicUsize::new(0xfee0_0000);
const LAPIC_ID: usize = 0x20;
const LAPIC_EOI: usize = 0xb0;
const LAPIC_ICR_LOW: usize = 0x300; // the interrupt command register: writing it sends
const LAPIC_ICR_HIGH: usize = 0x310; // the message, to the APIC whose id is here
const LAPIC_SPURIOUS: usize = 0xf0;
const LAPIC_LVT_TIMER: usize = 0x320;
const LAPIC_INITIAL_COUNT: usize = 0x380;
const LAPIC_CURRENT_COUNT: usize = 0x390;
const LAPIC_DIVIDE: usize = 0x3e0;
const IA32_TSC_DEADLINE: u32 = 0x6e0;
const LVT_MASKED: u32 = 1 << 16;
const LVT_TSC_DEADLINE: u32 = 1 << 18;

/// Whether the local APICs are in x2APIC mode, where registers are MSRs instead of memory.
/// Only the `pc` board turns it on.
static X2APIC: AtomicBool = AtomicBool::new(false);
const IA32_APIC_BASE: u32 = 0x1b;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC: u64 = 1 << 10;
/// An xAPIC register at offset `r` is MSR `X2APIC_MSRS + (r >> 4)`.
const X2APIC_MSRS: u32 = 0x800;
const X2APIC_ICR: u32 = 0x830;

fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: only architectural MSRs that this CPU is known to have are read.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack))
    };
    u64::from(high) << 32 | u64::from(low)
}

fn wrmsr(msr: u32, value: u64) {
    // SAFETY: as for `rdmsr`; the callers write values the architecture defines.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack))
    };
}

/// Move this CPU's local APIC to x2APIC mode. From disabled it has to go through enabled.
fn enter_x2apic() {
    let base = rdmsr(IA32_APIC_BASE);
    if base & APIC_BASE_X2APIC == 0 {
        wrmsr(IA32_APIC_BASE, base | APIC_BASE_ENABLE);
        wrmsr(IA32_APIC_BASE, base | APIC_BASE_ENABLE | APIC_BASE_X2APIC);
    }
}

/// Use x2APIC mode if the CPU has it. Firmware may have turned it on already, and it can't
/// be turned off without a reset of the APIC's state, so this is the one path that works
/// wherever the firmware left it. Call on the boot CPU, before any other starts.
#[cfg_attr(not(feature = "board-pc"), allow(dead_code))]
fn enable_x2apic_if_available() {
    const CPUID_X2APIC: u32 = 1 << 21;
    let features = core::arch::x86_64::__cpuid(1).ecx;
    if features & CPUID_X2APIC != 0 {
        enter_x2apic();
        X2APIC.store(true, Ordering::Release);
    }
}

/// A started CPU's local APIC follows the boot CPU's.
fn join_x2apic() {
    if X2APIC.load(Ordering::Acquire) {
        enter_x2apic();
    }
}

fn lapic_read(register: usize) -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        return rdmsr(X2APIC_MSRS + (register >> 4) as u32) as u32;
    }
    unsafe { read_volatile((LAPIC.load(Ordering::Relaxed) + register) as *const u32) }
}

fn lapic_write(register: usize, value: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        return wrmsr(X2APIC_MSRS + (register >> 4) as u32, u64::from(value));
    }
    unsafe {
        write_volatile(
            (LAPIC.load(Ordering::Relaxed) + register) as *mut u32,
            value,
        )
    }
}

/// Use the address ACPI gives for the local APICs. It must be in the 4 GiB `_start` maps.
#[cfg_attr(not(feature = "board-pc"), allow(dead_code))]
fn set_lapic_base(address: u64) {
    assert!(
        address < 1 << 32,
        "the local APIC is at {address:#x}, above 4 GiB"
    );
    LAPIC.store(address as usize, Ordering::Relaxed);
}

/// This CPU's local APIC id.
fn apic_id() -> u32 {
    let id = lapic_read(LAPIC_ID);
    if X2APIC.load(Ordering::Relaxed) {
        id
    } else {
        id >> 24
    }
}

/// Send the interrupt command `command` to the local APIC with id `apic_id`.
fn send_ipi(apic_id: u32, command: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        wrmsr(X2APIC_ICR, u64::from(apic_id) << 32 | u64::from(command));
    } else {
        const SEND_PENDING: u32 = 1 << 12;
        while lapic_read(LAPIC_ICR_LOW) & SEND_PENDING != 0 {
            core::hint::spin_loop();
        }
        lapic_write(LAPIC_ICR_HIGH, apic_id << 24);
        lapic_write(LAPIC_ICR_LOW, command);
    }
}

/// The function `init_timer` installed, run on every timer tick.
static ON_TICK: Global<Option<fn()>> = Global::new(None);
/// The deadline `set_deadline` armed.
static DEADLINE: Global<u64> = Global::new(u64::MAX);
/// The APIC timer's rate, measured by `init_timer`.
static APIC_TICKS_PER_MS: Global<u64> = Global::new(0);
/// The timer mode selected by `init_x86_timer`.
static TIMER_MODE: Global<X86TimerMode> = Global::new(X86TimerMode::ApicCountdown);

/// The x86 timer features visible on this CPU and whether this board can use TSC deadlines
/// with its platform clock.
pub fn x86_timer_capabilities() -> X86TimerCapabilities {
    let max_basic = core::arch::x86_64::__cpuid(0).eax;
    let max_extended = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    let (leaf1_ecx, leaf1_edx) = if max_basic >= 1 {
        let leaf1 = core::arch::x86_64::__cpuid(1);
        (leaf1.ecx, leaf1.edx)
    } else {
        (0, 0)
    };
    let invariant_tsc = if max_extended >= 0x8000_0007 {
        core::arch::x86_64::__cpuid(0x8000_0007).edx
    } else {
        0
    };
    X86TimerCapabilities::from_cpuid(
        max_basic,
        leaf1_ecx,
        leaf1_edx,
        max_extended,
        invariant_tsc,
        cfg!(feature = "board-pc"),
    )
}

/// The local APIC identifier of the CPU running this code.
pub fn x86_apic_id() -> u32 {
    apic_id()
}

/// Configure the x86 local APIC timer in the requested mode. Countdown remains the default
/// used by existing kernels; TSC-deadline is accepted only when the CPU and board clock are
/// both suitable.
pub fn init_x86_timer(mode: X86TimerMode, on_tick: fn()) -> Result<(), &'static str> {
    let capabilities = x86_timer_capabilities();
    if !capabilities.local_apic {
        return Err("the local APIC timer is unavailable");
    }
    if mode == X86TimerMode::TscDeadline && !capabilities.usable_tsc_deadline {
        if !capabilities.tsc_deadline {
            return Err("the CPU does not support TSC-deadline mode");
        }
        if !capabilities.invariant_tsc {
            return Err("the TSC is not reported invariant");
        }
        return Err("this board's clock is not the TSC");
    }

    Board::without_interrupts(|| {
        ON_TICK.set(Some(on_tick));
        TIMER_MODE.set(mode);
        DEADLINE.set(u64::MAX);
        const APIC_ENABLE: u32 = 1 << 8;
        lapic_write(LAPIC_SPURIOUS, APIC_ENABLE | SPURIOUS_VECTOR as u32);
        lapic_write(LAPIC_DIVIDE, 0b0011); // count at the APIC's clock / 16
        lapic_write(LAPIC_LVT_TIMER, LVT_MASKED | TIMER_VECTOR as u32);
        lapic_write(LAPIC_INITIAL_COUNT, 0);

        match mode {
            X86TimerMode::ApicCountdown => {
                const MEASURE_MS: u64 = 10;
                if capabilities.tsc_deadline {
                    wrmsr(IA32_TSC_DEADLINE, 0);
                }
                lapic_write(LAPIC_INITIAL_COUNT, u32::MAX);
                crate::delay_ms(MEASURE_MS);
                let counted = u32::MAX - lapic_read(LAPIC_CURRENT_COUNT);
                APIC_TICKS_PER_MS.set((u64::from(counted) / MEASURE_MS).max(1));
                lapic_write(LAPIC_INITIAL_COUNT, 0);
                lapic_write(LAPIC_LVT_TIMER, TIMER_VECTOR as u32);
            }
            X86TimerMode::TscDeadline => {
                wrmsr(IA32_TSC_DEADLINE, 0);
                lapic_write(LAPIC_LVT_TIMER, TIMER_VECTOR as u32 | LVT_TSC_DEADLINE);
            }
        }
        Ok(())
    })
}

/// Called by `green_tea_timer_entry`, with interrupts off (it's an interrupt gate).
#[unsafe(no_mangle)]
extern "C" fn green_tea_timer() {
    // Acknowledge first: on_tick may switch tasks and not come back for a long time.
    lapic_write(LAPIC_EOI, 0);
    // The APIC can't take back an interrupt it has raised, so a tick can be stale: one
    // that fired while interrupts were off, before a later `set_deadline`. It can also be
    // a little early, from converting the deadline to APIC ticks. Either way, wait for the
    // deadline that's armed now.
    let deadline = DEADLINE.get();
    if Board::ticks() < deadline {
        Board::set_deadline(deadline);
        return;
    }
    DEADLINE.set(u64::MAX); // one tick per deadline
    if let Some(on_tick) = ON_TICK.get() {
        on_tick();
    }
}

/// What runs when a device interrupts, if a board has asked for any.
static ON_DEVICE: Global<Option<fn(usize)>> = Global::new(None);

/// Called by a `green_tea_device_*` stub, with interrupts off.
#[unsafe(no_mangle)]
extern "C" fn green_tea_device(vector: usize) {
    if let Some(on_device) = ON_DEVICE.get() {
        on_device(vector);
    }
    lapic_write(LAPIC_EOI, 0);
}

impl TimerInterrupt for Board {
    /// Turn the local APIC on in countdown mode, preserving the existing board behavior.
    fn init_timer(on_tick: fn()) {
        init_x86_timer(X86TimerMode::ApicCountdown, on_tick)
            .expect("the local APIC timer is required");
    }

    /// Start the APIC timer's one-shot count for the time left until `deadline`.
    fn set_deadline(deadline: u64) {
        Self::without_interrupts(|| {
            DEADLINE.set(deadline);
            match TIMER_MODE.get() {
                X86TimerMode::ApicCountdown => {
                    if deadline == u64::MAX {
                        lapic_write(LAPIC_INITIAL_COUNT, 0); // stops it
                        return;
                    }
                    let wait = u128::from(deadline.saturating_sub(Self::ticks()));
                    let count = wait * u128::from(APIC_TICKS_PER_MS.get())
                        / u128::from(Self::ticks_per_ms());
                    lapic_write(
                        LAPIC_INITIAL_COUNT,
                        count.clamp(1, u128::from(u32::MAX)) as u32,
                    );
                }
                X86TimerMode::TscDeadline => {
                    wrmsr(
                        IA32_TSC_DEADLINE,
                        if deadline == u64::MAX { 0 } else { deadline },
                    );
                }
            }
        });
    }

    fn interrupts_on() {
        unsafe { asm!("sti", options(nomem, nostack)) };
    }

    fn interrupts_off() -> bool {
        let rflags: u64;
        unsafe { asm!("pushfq", "pop {}", "cli", out(reg) rflags, options(nomem)) };
        rflags & RFLAGS_IF != 0
    }
}

// ---- Paging ---------------------------------------------------------------------------

/// `_start` identity-maps the first 4 GiB with 2 MiB pages. The stack pool is one of them;
/// this replaces it with a table of 4 KiB pages in which the guard pages are missing. The
/// heap is in two or three more, and each of those gets a table in which the heap's pages
/// are missing until they are first touched.
mod paging {
    use alloc::alloc::{Layout, alloc_zeroed, handle_alloc_error};
    use alloc::boxed::Box;
    use crate::Global;
    use crate::{pages, stack};
    use core::arch::asm;

    const PRESENT: u64 = 1 << 0;
    const WRITABLE: u64 = 1 << 1;
    const MIB2: usize = 2 << 20;

    #[repr(C, align(4096))]
    struct Table([u64; 512]);

    const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
    const USER: u64 = 1 << 2;

    unsafe extern "C" {
        static boot_pml4: [u64; 512];
    }

    /// One user mapping set alongside the existing supervisor-only kernel mappings.
    pub(super) struct UserAddressSpace {
        root: Box<Table>,
        _tables: [Box<Table>; 3],
    }

    impl UserAddressSpace {
        pub(super) fn new(user_base: usize, code: usize, stack: usize) -> Result<Self, &'static str> {
            const USER_END: usize = 0x0000_8000_0000_0000;
            let Some(user_end) = user_base.checked_add(2 * pages::PAGE) else {
                return Err("user range overflows");
            };
            if !user_base.is_multiple_of(pages::PAGE)
                || user_end > USER_END
                || (user_base >> 39) & 511 != 255
                || (user_base + pages::PAGE) >> 39 & 511 != 255
                || !code.is_multiple_of(pages::PAGE)
                || !stack.is_multiple_of(pages::PAGE)
                || code == stack
                || (code as u64) & !ADDRESS != 0
                || (stack as u64) & !ADDRESS != 0
            {
                return Err("invalid user mapping geometry");
            }

            let mut root = zeroed_table();
            let mut pdpt = zeroed_table();
            let mut pd = zeroed_table();
            let mut pt = zeroed_table();
            // SAFETY: this is called on the boot CPU after board paging is finalized; the
            // boot root is immutable while a process address space is being constructed.
            unsafe {
                let source = core::ptr::addr_of!(boot_pml4).cast::<u64>();
                for (index, entry) in root.0.iter_mut().enumerate() {
                    *entry = source.add(index).read_volatile();
                }
            }

            let pml4_index = (user_base >> 39) & 511;
            let pdpt_index = (user_base >> 30) & 511;
            let pd_index = (user_base >> 21) & 511;
            let code_index = (user_base >> 12) & 511;
            let stack_index = ((user_base + pages::PAGE) >> 12) & 511;
            if root.0[pml4_index] != 0 || pdpt_index != ((user_base + pages::PAGE) >> 30) & 511
                || pd_index != ((user_base + pages::PAGE) >> 21) & 511
                || stack_index == code_index
            {
                return Err("user range overlaps an existing mapping");
            }

            pdpt.0[pdpt_index] = table_address(&pd) | PRESENT | WRITABLE | USER;
            pd.0[pd_index] = table_address(&pt) | PRESENT | WRITABLE | USER;
            pt.0[code_index] = code as u64 | PRESENT | USER;
            pt.0[stack_index] = stack as u64 | PRESENT | WRITABLE | USER;
            root.0[pml4_index] = table_address(&pdpt) | PRESENT | WRITABLE | USER;

            Ok(Self { root, _tables: [pdpt, pd, pt] })
        }

        pub(super) fn root(&self) -> usize {
            table_address(&self.root) as usize
        }
    }

    fn table_address(table: &Table) -> u64 {
        let address = table as *const Table as usize;
        assert!(address.is_multiple_of(pages::PAGE) && (address as u64) & !ADDRESS == 0);
        address as u64
    }

    fn zeroed_table() -> Box<Table> {
        let layout = Layout::new::<Table>();
        // SAFETY: the layout has the table's 4 KiB alignment, and every bit pattern of its
        // u64 entries is valid; the allocation remains owned by the returned Box.
        let table = unsafe { alloc_zeroed(layout) } as *mut Table;
        if table.is_null() {
            handle_alloc_error(layout);
        }
        // SAFETY: `alloc_zeroed` returned a live allocation with exactly this layout.
        unsafe { Box::from_raw(table) }
    }

    pub(super) fn current_root() -> usize {
        let root: u64;
        unsafe { asm!("mov {}, cr3", out(reg) root, options(nomem, nostack, preserves_flags)) };
        (root & ADDRESS) as usize
    }

    /// # Safety
    /// `root` must point to a complete, aligned page-table tree that retains every mapping
    /// needed by the current kernel context.
    pub(super) unsafe fn activate(root: usize) {
        assert!(root.is_multiple_of(pages::PAGE) && (root as u64) & !ADDRESS == 0);
        unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) };
    }

    static mut STACKS_4K: Table = Table([0; 512]);
    /// For the 2 MiB pages the heap is in. The heap is 4 MiB and starts wherever .stack
    /// ends, so it is in three of them, and shares the first and the last with other
    /// sections; or in two, if it starts on a 2 MiB boundary, and then the third table is
    /// not used: the next 2 MiB page is the stack pool's.
    static mut HEAP_4K: [Table; HEAP_TABLES] = [const { Table([0; 512]) }; HEAP_TABLES];
    const HEAP_TABLES: usize = 3;

    unsafe extern "C" {
        /// `_start`'s four page directories, back to back: entry `i` maps `i` × 2 MiB.
        static mut boot_pds: [u64; 2048];
    }

    pub fn enable_guard_pages() {
        let stacks = stack::region_start();
        assert!(stacks.is_multiple_of(MIB2) && stacks < 2048 * MIB2);
        unsafe {
            // Only ever touched here, at boot: no other references exist.
            let (pool, pds) = (&raw mut STACKS_4K, &raw mut boot_pds);
            for (i, entry) in (*pool)
                .0
                .iter_mut()
                .enumerate()
            {
                *entry = (stacks + i * stack::PAGE) as u64 | PRESENT | WRITABLE;
            }
            for guard in stack::guard_pages() {
                (*pool).0[(guard - stacks) / stack::PAGE] = 0; // not present: any access faults
            }
            (*pds)[stacks / MIB2] = pool as u64 | PRESENT | WRITABLE;
            // Reloading cr3 flushes the TLB, and with it the old 2 MiB mapping.
            asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack));
        }
    }

    /// Replace the 2 MiB pages the heap is in with tables of 4 KiB pages that map what
    /// else is there as before, and leave every page of the heap out.
    pub fn unmap_heap() {
        let heap = pages::heap_range();
        let base = heap.start & !(MIB2 - 1);
        assert!(heap.end <= base + HEAP_TABLES * MIB2 && heap.end <= stack::region_start());
        unsafe {
            // Only ever touched here, at boot: no other references exist.
            let (tables, pds) = (&raw mut HEAP_4K, &raw mut boot_pds);
            for (t, table) in (*tables)
                .iter_mut()
                .enumerate()
                .take((heap.end - base).div_ceil(MIB2))
            {
                for (i, entry) in table
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let page = base + t * MIB2 + i * pages::PAGE;
                    *entry = if heap.contains(&page) {
                        0
                    } else {
                        page as u64 | PRESENT | WRITABLE
                    };
                }
                (*pds)[base / MIB2 + t] = table as *mut Table as u64 | PRESENT | WRITABLE;
            }
            asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack));
        }
    }

    /// What the CPU does on a TLB miss, in software: start at the table cr3 names, and at
    /// each of the four levels take nine more bits of the address as an index. An entry
    /// with the page-size bit set is a leaf, and ends the walk, as does any entry at the
    /// last level.
    pub fn walk(addr: usize) -> [Option<pages::Step>; 4] {
        use pages::PointsTo::{Nothing, Page, Table};
        const PAGE_SIZE: u64 = 1 << 7;
        const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
        let cr3: u64;
        unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
        let mut table = (cr3 & ADDRESS) as usize;
        let mut steps = [None; 4];
        for (level, step) in steps
            .iter_mut()
            .enumerate()
        {
            let shift = 39 - 9 * level;
            let index = (addr >> shift) & 511;
            // SAFETY: a table is 512 entries, and the tables are mapped where they are.
            let entry = unsafe {
                (table as *const u64)
                    .add(index)
                    .read_volatile()
            };
            let target = (entry & ADDRESS) as usize;
            let points_to = if entry & PRESENT == 0 {
                Nothing
            } else if level == 3 || entry & PAGE_SIZE != 0 {
                Page {
                    frame: target & !((1 << shift) - 1),
                    size: 1 << shift,
                }
            } else {
                Table(target)
            };
            *step = Some(pages::Step {
                index,
                entry,
                points_to,
            });
            let Table(next) = points_to else { break };
            table = next;
        }
        steps
    }

    /// Make `len` bytes at `addr` reachable, for a device that firmware put above the 4 GiB
    /// `_start` maps: identity-mapped, with 2 MiB pages. Call at boot, on the boot CPU.
    #[cfg_attr(not(feature = "board-pc"), allow(dead_code))]
    pub fn map_high(addr: usize, len: usize) -> Result<(), &'static str> {
        map_above_4g(addr, len, 0)
    }

    /// Make a device's registers reachable and uncached, whatever the firmware's MTRRs say.
    /// With the PAT at its reset value, PCD and PWT together select uncacheable. The 2 MiB
    /// pages it touches must hold no part of the kernel. Call at boot, on the boot CPU.
    #[cfg_attr(not(feature = "board-pc"), allow(dead_code))]
    pub fn map_device(addr: usize, len: usize) -> Result<(), &'static str> {
        const UNCACHED: u64 = 1 << 3 | 1 << 4;
        const PAGE_SIZE: u64 = 1 << 7;
        unsafe extern "C" {
            fn _start();
            static __kernel_end: u8;
        }
        map_above_4g(addr, len, UNCACHED)?;
        if addr >= 1 << 32 {
            return Ok(());
        }
        let kernel =
            (_start as *const () as usize & !(MIB2 - 1))..(&raw const __kernel_end as usize);
        let (first, last) = (
            addr & !(MIB2 - 1),
            (addr + len - 1).min((1 << 32) - 1) & !(MIB2 - 1),
        );
        // SAFETY: at boot, on the boot CPU; each index is within the 2048 entries.
        unsafe {
            let pds = (&raw mut boot_pds).cast::<u64>();
            for page in (first..=last).step_by(MIB2) {
                let entry = pds.add(page / MIB2);
                if kernel.start < page + MIB2 && page < kernel.end || entry.read() & PAGE_SIZE == 0
                {
                    return Err("a device shares a 2 MiB page with the kernel");
                }
                entry.write(entry.read() | UNCACHED);
            }
            asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack));
        }
        Ok(())
    }

    #[cfg_attr(not(feature = "board-pc"), allow(dead_code))]
    fn map_above_4g(addr: usize, len: usize, cache: u64) -> Result<(), &'static str> {
        const PAGE_SIZE: u64 = 1 << 7;
        const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
        const TABLES: usize = 8;
        static mut HIGH: [Table; TABLES] = [const { Table([0; 512]) }; TABLES];
        static USED: Global<usize> = Global::new(0);
        unsafe extern "C" {
            static mut boot_pml4: [u64; 512];
        }
        /// The table `entry` points at, made if there is none yet.
        unsafe fn next_level(entry: *mut u64) -> Result<*mut u64, &'static str> {
            unsafe {
                if entry.read() & PRESENT == 0 {
                    let used = USED.get();
                    if used == TABLES {
                        return Err("out of page tables for devices above 4 GiB");
                    }
                    USED.set(used + 1);
                    entry.write(
                        (&raw mut HIGH)
                            .cast::<Table>()
                            .add(used) as u64
                            | PRESENT
                            | WRITABLE,
                    );
                }
                Ok((entry.read() & ADDRESS) as *mut u64)
            }
        }
        if addr + len <= 1 << 32 {
            return Ok(());
        }
        if addr < 1 << 32 {
            return Err("a device across the 4 GiB line");
        }
        let (first, last) = (addr & !(MIB2 - 1), (addr + len - 1) & !(MIB2 - 1));
        // SAFETY: at boot, on the boot CPU; the tables are in the identity map.
        unsafe {
            for page in (first..=last).step_by(MIB2) {
                let pdpt = next_level(
                    (&raw mut boot_pml4)
                        .cast::<u64>()
                        .add(page >> 39 & 511),
                )?;
                let pd = next_level(pdpt.add(page >> 30 & 511))?;
                pd.add(page >> 21 & 511)
                    .write(page as u64 | PRESENT | WRITABLE | PAGE_SIZE | cache);
            }
            asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack));
        }
        Ok(())
    }

    /// The entry for a page of the heap.
    fn heap_entry(page: usize) -> *mut u64 {
        let heap = pages::heap_range();
        let base = heap.start & !(MIB2 - 1);
        assert!(heap.contains(&page));
        let index = (page - base) / pages::PAGE;
        assert!(index < HEAP_TABLES * 512);
        // SAFETY: in bounds, and nothing holds a reference to the tables.
        unsafe {
            (&raw mut HEAP_4K)
                .cast::<u64>()
                .add(index)
        }
    }

    pub fn is_mapped(page: usize) -> bool {
        unsafe { heap_entry(page).read_volatile() & PRESENT != 0 }
    }

    /// Write the entry. Unmapping needs `invlpg` as well, since the CPU may have the
    /// translation in its TLB; an entry that wasn't present is never cached, so mapping
    /// needs nothing more.
    pub fn set_mapped(page: usize, mapped: bool) -> bool {
        let entry = heap_entry(page);
        let was_mapped = is_mapped(page);
        unsafe {
            if mapped {
                entry.write_volatile(page as u64 | PRESENT | WRITABLE);
            } else {
                entry.write_volatile(0);
                asm!("invlpg [{}]", in(reg) page, options(nostack, preserves_flags));
            }
        }
        was_mapped
    }
}
