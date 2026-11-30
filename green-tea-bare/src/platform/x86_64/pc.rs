//! A physical x86_64 PC, booted by GRUB from UEFI through Multiboot2. GRUB enters `_start`
//! in 32-bit protected mode with paging off, as PVH does, and leaves a description of the
//! machine in memory. Everything QEMU's board knows by address, this one looks up:
//!
//! - RAM and the command line (which test to run) from the Multiboot2 information
//! - the screen from the framebuffer GRUB set up, wherever it is and whatever its size
//! - the CPUs from ACPI's MADT, whose APIC ids can have gaps, so a CPU's number is its
//!   position in that list and not its APIC id
//! - the clock from the TSC, measured against the HPET or, on a machine without one, the
//!   ACPI power management timer
//!
//! Output goes to the screen, and to COM1 if there is one: a laptop has none, and QEMU's
//! serial port is how the tests read the result. Input comes from either, and from a PS/2
//! keyboard. It also runs in QEMU with UEFI firmware: `cargo xtask kernel --board pc`.

use super::{ON_DEVICE, apic_id, enable_x2apic_if_available, paging, set_lapic_base, traps, wake_cpu};
use crate::cpus::MAX;
use crate::event::Event;
use crate::platform::{Platform, TimerInterrupt};
use crate::{Framebuffer, pages};
use core::arch::{asm, global_asm};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use green_tea_acpi::{Acpi, Identity4G, IoApicEntry, IsaRoute};
use green_tea_capabilities::{BaseProfile, Capabilities};
use green_tea_clevo_lights::{EcPorts, Firmware, Lights};
use green_tea_framebuffer::Text;
use green_tea_i8042::Keyboard;
use green_tea_ioapic::{IoApic, Mmio, Route};
use green_tea_io::port::{inb, inl, outb};
use green_tea_multiboot2::{BOOT_MAGIC, Info};
use green_tea_nvme::Nvme;
use green_tea_ns16550::Ns16550Port;
use green_tea_pci::Ecam;
use green_tea_xhci::{ARENA_SIZE, Arena, PCI_CLASS, Xhci};

pub struct Pc;

global_asm!(
    r#"
    # The Multiboot2 header GRUB looks for in the first 32 KiB of the file: a magic number,
    # the architecture (0: 32-bit protected mode), its length and a checksum, then tags.
    # The framebuffer tag asks for a 32-bit graphics mode of any size, and is optional.
    .section .multiboot2, "a"
    .balign 8
mb2_start:
    .long 0xe85250d6
    .long 0
    .long mb2_end - mb2_start
    .long 0x100000000 - (0xe85250d6 + (mb2_end - mb2_start))
    .short 5, 1
    .long 20
    .long 0, 0, 32
    .balign 8
    .short 0, 0
    .long 8
mb2_end:
    .section .text, "ax"
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static green_tea_boot_magic: u32;
    static green_tea_boot_info: u32;
    static __heap_start: u8;
    static __kernel_end: u8;
}

const COM1: u16 = 0x3f8;
/// Where the screen's text starts when the demos' 640×480 leaves room beside or below it.
const BESIDE_DEMO: usize = 648;
const BELOW_DEMO: usize = 488;
/// Where `start_cpu`'s trampoline goes (see `AP_TRAMPOLINE`), which must be free RAM.
const TRAMPOLINE_PAGE: u64 = 0x8000;
const CALIBRATE_MS: u64 = 10;
const PM_TIMER_HZ: u64 = 3_579_545;

static HAS_SERIAL: AtomicBool = AtomicBool::new(false);
static TSC_PER_MS: AtomicU64 = AtomicU64::new(1);
static RAM_END: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE_FREE: AtomicBool = AtomicBool::new(false);
/// Each CPU's APIC id, by CPU number. Written once by `init`, before any other CPU starts.
static APIC_IDS: [AtomicU32; MAX] = [const { AtomicU32::new(0) }; MAX];
static CPU_COUNT: AtomicUsize = AtomicUsize::new(1);

/// Held while drawing a character. Whoever finds it taken (another CPU, or an interrupt
/// that came in the middle of one) leaves the character off the screen: losing a letter is
/// better than a deadlock in `panic!`.
static TEXT_BUSY: AtomicBool = AtomicBool::new(false);
static mut TEXT: Option<Text> = None;
static mut SCREEN: Option<Framebuffer> = None;
/// The USB controller with a keyboard on it, guarded by KEYBOARD_BUSY as the PS/2 one is.
static mut USB: Option<Xhci> = None;
/// What the USB controllers read and write. In .bss, so that it is mapped from the start.
#[repr(align(4096))]
struct UsbMemory(#[allow(dead_code)] [u8; USB_MEMORY]);
const USB_MEMORY: usize = ARENA_SIZE;
static mut USB_ARENA: UsbMemory = UsbMemory([0; USB_MEMORY]);
/// What the demos draw on when GRUB found no screen we can use.
const OFFSCREEN_W: usize = 640;
const OFFSCREEN_H: usize = 480;
static mut OFFSCREEN: [u32; OFFSCREEN_W * OFFSCREEN_H] = [0; OFFSCREEN_W * OFFSCREEN_H];
/// PCI segment 0's ECAM window, once it is mapped: its base (0 for none), and its first and
/// last bus, in the low two bytes.
static ECAM_BASE: AtomicU64 = AtomicU64::new(0);
static ECAM_BUSES: AtomicU32 = AtomicU32::new(0);
/// What the NVMe controller reads and writes, for the one driver `find_nvme` makes.
static mut NVME_MEMORY: green_tea_nvme::Memory = green_tea_nvme::Memory::new();
static NVME_TAKEN: AtomicBool = AtomicBool::new(false);
/// How many NVMe controllers `find_nvme` looks through.
const MAX_NVME: usize = 8;
/// The input interrupts: the vectors of the devices that can wake a waiting console.
const KEYBOARD_VECTOR: usize = 49;
const SERIAL_VECTOR: usize = 50;
const MOUSE_VECTOR: usize = 51;
const IRQ_KEYBOARD: u8 = 1;
const IRQ_SERIAL: u8 = 4;
const IRQ_MOUSE: u8 = 12;
const MAX_IO_APICS: usize = 4;
/// How long a halted CPU waits before looking for input anyway. If the interrupts don't
/// work on some machine the keyboard is slow, and never dead. A USB keyboard is polled, so
/// with one attached the wait is short.
const BACKUP_MS: u64 = 50;
const BACKUP_USB_MS: u64 = 2;
/// What the ACPI tables say about the routes, kept from `init` for the first read.
struct InputRoutes {
    apics: [IoApicEntry; MAX_IO_APICS],
    count: usize,
    keyboard: IsaRoute,
    serial: IsaRoute,
    mouse: IsaRoute,
}
static mut INPUT_ROUTES: Option<InputRoutes> = None;
static INPUT: Event = Event::new();
static INPUT_STARTED: AtomicBool = AtomicBool::new(false);
static INPUT_SETUP: AtomicBool = AtomicBool::new(false);
static INPUT_AVAILABLE: AtomicBool = AtomicBool::new(false);
static KEYBOARD_IRQS: AtomicU64 = AtomicU64::new(0);
static SERIAL_IRQS: AtomicU64 = AtomicU64::new(0);
static MOUSE_IRQS: AtomicU64 = AtomicU64::new(0);
static BACKUP_TICKS: AtomicU64 = AtomicU64::new(0);
static HALTS: AtomicU64 = AtomicU64::new(0);
/// The DSDT's table id, length and checksum, which say which firmware this is.
static DSDT_TABLE_ID: AtomicU64 = AtomicU64::new(0);
static DSDT_LENGTH: AtomicU32 = AtomicU32::new(0);
static DSDT_CHECKSUM: AtomicU8 = AtomicU8::new(0);
static KEYBOARD_BUSY: AtomicBool = AtomicBool::new(false);
static mut KEYBOARD: Keyboard = Keyboard::new();
const KERNEL_KEYBOARD_OWNER: u8 = 0;
const USER_KEYBOARD_OWNER: u8 = 1;
const USER_KEY_CAPACITY: usize = 32;
static KEYBOARD_OWNER: AtomicU8 = AtomicU8::new(KERNEL_KEYBOARD_OWNER);
static USER_KEYS: [AtomicU8; USER_KEY_CAPACITY] = [const { AtomicU8::new(0) }; USER_KEY_CAPACITY];
static USER_KEY_HEAD: AtomicUsize = AtomicUsize::new(0);
static USER_KEY_TAIL: AtomicUsize = AtomicUsize::new(0);
static USER_KEY_DROPS: AtomicU64 = AtomicU64::new(0);
static KEYBOARD_AVAILABLE: AtomicBool = AtomicBool::new(false);
/// The test named on the command line.
static mut TEST: [u8; 16] = [0; 16];
static TEST_LEN: AtomicUsize = AtomicUsize::new(0);

/// Whether a UART answers at COM1, by what it does with its scratch register. If so, set
/// it to 115200 8N1: no firmware has to have done that.
fn init_serial() -> bool {
    // SAFETY: on a machine without a UART these ports read as 0xff and ignore writes.
    unsafe {
        outb(COM1 + 7, 0x5a);
        if inb(COM1 + 7) != 0x5a {
            return false;
        }
        outb(COM1 + 7, 0xa5);
        if inb(COM1 + 7) != 0xa5 {
            return false;
        }
        outb(COM1 + 1, 0x00); // no interrupts
        outb(COM1 + 3, 0x80); // the divisor latch
        outb(COM1, 1); // 115200 baud
        outb(COM1 + 1, 0);
        outb(COM1 + 3, 0x03); // 8 bits, no parity, one stop bit
        outb(COM1 + 2, 0x07); // FIFOs on, and cleared
    }
    true
}

fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reads a counter.
    unsafe { asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack)) };
    u64::from(high) << 32 | u64::from(low)
}

/// How many TSC ticks a millisecond is, measured over `CALIBRATE_MS` against a clock whose
/// rate ACPI lets us know.
fn measure_tsc(acpi: Option<&Acpi<Identity4G>>) -> u64 {
    let acpi = acpi.unwrap_or_else(|| panic!("no ACPI tables, so no clock to measure the TSC with"));
    let (start, end) = if let Some(hpet) = acpi.hpet().filter(|&a| a < 1 << 32) {
        let hpet = hpet as usize;
        paging::map_device(hpet, 0x400).unwrap_or_else(|e| panic!("hpet: {e}"));
        // SAFETY: ACPI's address for the HPET, inside the identity map.
        unsafe {
            let config = (hpet + 0x10) as *mut u64;
            write_volatile(config, read_volatile(config) | 1);
            let period_fs = read_volatile(hpet as *const u64) >> 32;
            let counter = (hpet + 0xf0) as *const u64;
            let wait = CALIBRATE_MS * 1_000_000_000_000 / period_fs;
            let (from, start) = (read_volatile(counter), rdtsc());
            while read_volatile(counter).wrapping_sub(from) < wait {}
            (start, rdtsc())
        }
    } else if let Some(port) = acpi.pm_timer_port() {
        const MASK: u32 = 0x00ff_ffff; // 24 bits is all a timer is sure to have
        let wait = (PM_TIMER_HZ * CALIBRATE_MS / 1000) as u32;
        // SAFETY: ACPI's port for the timer; reading it has no effect.
        unsafe {
            let (from, start) = (inl(port) & MASK, rdtsc());
            while (inl(port) & MASK).wrapping_sub(from) & MASK < wait {}
            (start, rdtsc())
        }
    } else {
        panic!("ACPI lists neither an HPET nor a power management timer");
    };
    ((end - start) / CALIBRATE_MS).max(1)
}

/// Keep the screen, and start the text console on the part the demos don't draw on.
fn init_screen(info: &Info) {
    let Some(d) = info.display().filter(|d| d.xrgb) else { return };
    if let Err(e) = paging::map_high(d.addr as usize, d.pitch as usize * d.height as usize) {
        crate::println!("framebuffer: {e}");
        return;
    }
    let (w, h) = (d.width as usize, d.height as usize);
    // SAFETY: GRUB's framebuffer, of this shape, now mapped; nothing else uses that memory.
    let mut fb = unsafe { Framebuffer::new(d.addr as *mut u32, w, h, d.pitch as usize / 4) };
    fb.fill_rect(0, 0, w, h, 0); // the firmware's logo and GRUB's text are still there
    let (x, y) = if w >= 1024 {
        (BESIDE_DEMO, 0)
    } else if h >= 600 {
        (0, BELOW_DEMO)
    } else {
        (0, 0)
    };
    // SAFETY: at boot, on the only CPU, with interrupts off.
    unsafe {
        SCREEN = Some(fb);
        TEXT = Some(Text::new(fb, x, y, w - x, h - y));
    }
}

/// Find the xHCI controllers through ACPI's MCFG table, and start reading the first USB
/// keyboard on them. A machine without one still boots: USB is only a way to type.
fn init_usb(acpi: Option<&Acpi<Identity4G>>) {
    if crate::capabilities::BUILD_PROFILE.base == BaseProfile::Black {
        crate::println!("usb: refusing DMA-capable assignment without IOMMU enforcement");
        return;
    }
    let Some((base, buses)) = acpi.and_then(|a| a.ecam()).filter(|(base, _)| *base < 1 << 32) else { return };
    let window = base as usize + ((*buses.start() as usize) << 20);
    let window_len = (*buses.end() as usize - *buses.start() as usize + 1) << 20;
    if let Err(e) = paging::map_device(window, window_len) {
        return crate::println!("usb: {e}");
    }
    ECAM_BUSES.store(u32::from(*buses.start()) << 8 | u32::from(*buses.end()), Ordering::Relaxed);
    ECAM_BASE.store(base, Ordering::Release);
    let ecam = Ecam(base as usize);
    // SAFETY: at boot, on the only CPU; nothing else uses the arena.
    let mut arena = unsafe { Arena::new((&raw mut USB_ARENA).cast::<u8>(), USB_MEMORY) };
    let mut found = None;
    ecam.for_each_function_on(buses, |function| {
        if found.is_some() || ecam.read_u32(function, 8) >> 8 != PCI_CLASS {
            return;
        }
        let Some(bar) = ecam.bar(function, 0) else { return };
        if let Err(e) = paging::map_device(bar as usize, 0x10000) {
            return crate::println!("usb: {e}");
        }
        ecam.enable_memory(function);
        // SAFETY: Green runs this in-kernel driver as trusted code; DMA isolation is not
        // claimed for this legacy identity-mapped deployment.
        unsafe { ecam.enable_bus_master(function) };
        let mark = arena.mark();
        // SAFETY: the function's registers, just mapped and enabled, and used only here.
        match unsafe { Xhci::new(bar as usize, &mut arena, crate::delay_ms) } {
            Ok(mut xhci) => {
                if let Some(port) = xhci.find_keyboard(&mut arena) {
                    crate::println!("usb: keyboard on port {port}");
                    found = Some(xhci);
                } else if xhci.stop() {
                    // SAFETY: that controller is halted, and no longer uses its memory.
                    unsafe { arena.rewind(mark) };
                }
            }
            Err(e) => crate::println!("usb: {e}"),
        }
    });
    // SAFETY: at boot, on the only CPU.
    unsafe { USB = found };
}

/// A device has something: wake whoever waits for input. The task reads the device, so
/// the handler doesn't need to, and stays this short.
fn on_input_interrupt(vector: usize) {
    let count = match vector {
        KEYBOARD_VECTOR => &KEYBOARD_IRQS,
        SERIAL_VECTOR => &SERIAL_IRQS,
        _ => &MOUSE_IRQS,
    };
    count.fetch_add(1, Ordering::Relaxed);
    if KEYBOARD_OWNER.load(Ordering::Acquire) == USER_KEYBOARD_OWNER
        && matches!(vector, KEYBOARD_VECTOR | MOUSE_VECTOR)
    {
        // SAFETY: the lease excludes kernel polling, this handler is the sole decoder
        // writer, and only the boot CPU receives these input routes.
        if let Some(input) = unsafe { (&raw mut KEYBOARD).as_mut() }.and_then(Keyboard::read_raw) {
            if !input.auxiliary {
                push_user_key(input.code);
            }
        }
        return;
    }
    INPUT.signal();
}

fn push_user_key(key: u8) {
    let head = USER_KEY_HEAD.load(Ordering::Relaxed);
    let next = (head + 1) & (USER_KEY_CAPACITY - 1);
    if next == USER_KEY_TAIL.load(Ordering::Acquire) {
        USER_KEY_DROPS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    USER_KEYS[head].store(key, Ordering::Relaxed);
    USER_KEY_HEAD.store(next, Ordering::Release);
}

fn pop_user_key() -> Option<u8> {
    let tail = USER_KEY_TAIL.load(Ordering::Relaxed);
    if tail == USER_KEY_HEAD.load(Ordering::Acquire) {
        return None;
    }
    let key = USER_KEYS[tail].load(Ordering::Relaxed);
    USER_KEY_TAIL.store((tail + 1) & (USER_KEY_CAPACITY - 1), Ordering::Release);
    Some(key)
}

fn on_backup_tick() {
    BACKUP_TICKS.fetch_add(1, Ordering::Relaxed);
    INPUT.signal();
}

/// Send one ISA interrupt to this CPU, through whichever IO APIC has its input.
fn route_irq(routes: &InputRoutes, irq: IsaRoute, vector: usize, destination: u8) -> bool {
    routes.apics[..routes.count].iter().any(|apic| {
        if paging::map_device(apic.address as usize, 0x1000).is_err() {
            return false;
        }
        let route = Route { vector: vector as u8, destination, active_low: irq.active_low, level: irq.level };
        IoApic::new(Mmio(apic.address as usize), apic.first_gsi).route(irq.gsi, route)
    })
}

/// Turn on the input interrupts, the first time something waits for input.
fn start_input_interrupts() -> bool {
    // SAFETY: only `init` writes it, before this can be called.
    let Some(routes) = (unsafe { (&raw const INPUT_ROUTES).as_ref() }).and_then(Option::as_ref) else { return false };
    let Ok(destination) = u8::try_from(apic_id()) else { return false }; // an IO APIC has 8 bits for it
    Pc::init_timer(on_backup_tick);
    ON_DEVICE.set(Some(on_input_interrupt));
    // SAFETY: on the boot CPU, with interrupts off, so nothing else uses the keyboard.
    let keyboard_available = if unsafe { (&raw mut KEYBOARD).as_mut() }.is_some_and(Keyboard::enable_interrupts) {
        let keyboard_route = route_irq(routes, routes.keyboard, KEYBOARD_VECTOR, destination);
        let mouse_route = route_irq(routes, routes.mouse, MOUSE_VECTOR, destination);
        if !keyboard_route || !mouse_route {
            crate::println!("interrupts: no IO APIC input for the keyboard");
        }
        keyboard_route && mouse_route
    } else {
        false
    };
    KEYBOARD_AVAILABLE.store(keyboard_available, Ordering::Release);
    if HAS_SERIAL.load(Ordering::Relaxed) && route_irq(routes, routes.serial, SERIAL_VECTOR, destination) {
        Ns16550Port(COM1).enable_receive_interrupt();
    }
    true
}

fn init_input_routes(acpi: Option<&Acpi<Identity4G>>) {
    let Some(acpi) = acpi else { return };
    let mut apics = [IoApicEntry::default(); MAX_IO_APICS];
    let count = acpi.io_apics(&mut apics);
    if count > 0 {
        let routes = InputRoutes {
            apics,
            count,
            keyboard: acpi.isa_route(IRQ_KEYBOARD),
            serial: acpi.isa_route(IRQ_SERIAL),
            mouse: acpi.isa_route(IRQ_MOUSE),
        };
        // SAFETY: at boot, on the only CPU.
        unsafe { INPUT_ROUTES = Some(routes) };
    }
}

fn with_input_setup<R>(f: impl FnOnce() -> R) -> R {
    let interrupts_were_on = Pc::interrupts_off();
    while INPUT_SETUP.swap(true, Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let result = f();
    INPUT_SETUP.store(false, Ordering::Release);
    if interrupts_were_on {
        Pc::interrupts_on();
    }
    result
}

/// Exclusive controller ownership retained by the kernel on behalf of one user process.
pub struct UserI8042Lease {
    _private: (),
}

impl UserI8042Lease {
    pub fn dropped_scan_codes(&self) -> u64 {
        USER_KEY_DROPS.load(Ordering::Relaxed)
    }
}

impl Drop for UserI8042Lease {
    fn drop(&mut self) {
        with_input_setup(|| {
            assert_eq!(KEYBOARD_OWNER.swap(KERNEL_KEYBOARD_OWNER, Ordering::AcqRel), USER_KEYBOARD_OWNER);
            USER_KEY_TAIL.store(USER_KEY_HEAD.load(Ordering::Acquire), Ordering::Release);
        });
    }
}

impl Pc {
    /// Transfer the controller to the user-process broker before kernel console input starts.
    pub fn claim_user_i8042() -> Result<UserI8042Lease, &'static str> {
        with_input_setup(|| {
            if INPUT_STARTED.load(Ordering::Acquire) {
                return Err("kernel input already owns the i8042");
            }
            if KEYBOARD_BUSY.load(Ordering::Acquire) {
                return Err("the i8042 is being polled");
            }
            if KEYBOARD_OWNER
                .compare_exchange(KERNEL_KEYBOARD_OWNER, USER_KEYBOARD_OWNER, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err("the i8042 already has an owner");
            }
            USER_KEY_HEAD.store(0, Ordering::Relaxed);
            USER_KEY_TAIL.store(0, Ordering::Relaxed);
            USER_KEY_DROPS.store(0, Ordering::Relaxed);
            let available = start_input_interrupts();
            INPUT_AVAILABLE.store(available, Ordering::Release);
            INPUT_STARTED.store(true, Ordering::Release);
            if !available || !KEYBOARD_AVAILABLE.load(Ordering::Acquire) {
                KEYBOARD_OWNER.store(KERNEL_KEYBOARD_OWNER, Ordering::Release);
                return Err("the i8042 keyboard and mouse IRQ routes are unavailable");
            }
            Ok(UserI8042Lease { _private: () })
        })
    }
}

/// What the input interrupts have done so far.
#[derive(Clone, Copy, Debug)]
pub struct InterruptCounts {
    pub keyboard: u64,
    pub mouse: u64,
    pub serial: u64,
    pub backup_timer: u64,
    pub halts: u64,
}

fn init_cpus(acpi: Option<&Acpi<Identity4G>>) {
    let boot = apic_id();
    APIC_IDS[0].store(boot, Ordering::Relaxed);
    let Some(acpi) = acpi else { return };
    let mut ids = [0; MAX];
    let count = acpi.apic_ids(boot, &mut ids).max(1);
    for (slot, id) in APIC_IDS.iter().zip(&ids[..count]) {
        slot.store(*id, Ordering::Relaxed);
    }
    CPU_COUNT.store(count, Ordering::Release);
}

/// The embedded controller's standard I/O ports.
pub struct EcPort;

impl EcPorts for EcPort {
    fn status(&mut self) -> u8 {
        // SAFETY: reading the EC's status has no effect.
        unsafe { inb(0x66) }
    }

    fn command(&mut self, value: u8) {
        // SAFETY: `Lights::new` has checked that this firmware's EC is the one it expects.
        unsafe { outb(0x66, value) }
    }

    fn data(&mut self, value: u8) {
        // SAFETY: as for `command`.
        unsafe { outb(0x62, value) }
    }
}

impl Pc {
    pub fn interrupt_counts() -> InterruptCounts {
        InterruptCounts {
            keyboard: KEYBOARD_IRQS.load(Ordering::Relaxed),
            mouse: MOUSE_IRQS.load(Ordering::Relaxed),
            serial: SERIAL_IRQS.load(Ordering::Relaxed),
            backup_timer: BACKUP_TICKS.load(Ordering::Relaxed),
            halts: HALTS.load(Ordering::Relaxed),
        }
    }

    /// The keyboard lights, if this is a firmware whose lights we know.
    pub fn keyboard_lights() -> Result<Lights<EcPort>, green_tea_clevo_lights::Error> {
        let firmware = Firmware {
            table_id: DSDT_TABLE_ID.load(Ordering::Relaxed).to_le_bytes(),
            length: DSDT_LENGTH.load(Ordering::Relaxed),
            checksum: DSDT_CHECKSUM.load(Ordering::Relaxed),
        };
        Lights::new(EcPort, crate::delay_ms, firmware)
    }

    /// Start the NVMe controller whose serial number is `serial`. Finding it means starting
    /// each controller to ask, and turning off the ones that don't match. Nothing is read
    /// from or written to their disks. Can be called once, and only while one CPU is
    /// running, since it changes the page tables.
    pub fn find_nvme(serial: &[u8]) -> Result<Option<Nvme>, &'static str> {
        if crate::capabilities::BUILD_PROFILE.base == BaseProfile::Black {
            return Err("NVMe assignment refused: no IOMMU DMA isolation backend is enabled");
        }
        if NVME_TAKEN.swap(true, Ordering::AcqRel) {
            return Err("the NVMe driver is already in use");
        }
        let base = ECAM_BASE.load(Ordering::Acquire);
        if base == 0 {
            return Ok(None);
        }
        let buses = ECAM_BUSES.load(Ordering::Relaxed);
        let ecam = Ecam(base as usize);
        let mut controllers = [None; MAX_NVME];
        let mut count = 0;
        ecam.for_each_function_on((buses >> 8) as u8..=buses as u8, |function| {
            if count < MAX_NVME
                && ecam.read_u32(function, 8) >> 8 == green_tea_nvme::PCI_CLASS
                && let Some(bar) = ecam.bar(function, 0)
            {
                controllers[count] = Some((function, bar));
                count += 1;
            }
        });
        for (function, bar) in controllers.into_iter().flatten() {
            paging::map_device(bar as usize, green_tea_nvme::REGISTERS)?;
            ecam.enable_memory(function);
            // SAFETY: as for the trusted Green in-kernel xHCI driver above.
            unsafe { ecam.enable_bus_master(function) };
            // SAFETY: the function's registers, just mapped and enabled. NVME_TAKEN makes
            // this the only driver, and the last controller was off before this one starts,
            // so one at a time uses NVME_MEMORY, which is in .bss.
            match unsafe { Nvme::new(bar as usize, &raw mut NVME_MEMORY, crate::delay_ms) } {
                Ok(nvme) if nvme.serial() == serial => return Ok(Some(nvme)),
                Ok(nvme) => crate::println!("nvme: passing over {:?}", core::str::from_utf8(nvme.serial()).unwrap_or("?")),
                Err(e) => crate::println!("nvme: {e}"),
            }
            // SAFETY: as above, and the driver for it is gone.
            unsafe { Nvme::disable(bar as usize, crate::delay_ms) }?;
        }
        Ok(None)
    }
}

impl Platform for Pc {
    const NAME: &'static str = "x86_64 (pc)";
    const CAPABILITIES: Capabilities = if cfg!(feature = "black") {
        Capabilities::PAGE_TABLES
            .union(Capabilities::GUARD_PAGES)
            .union(Capabilities::DEMAND_PAGING)
            .union(Capabilities::PROTECTED_ADDRESS_SPACES)
    } else {
        Capabilities::PAGE_TABLES
            .union(Capabilities::GUARD_PAGES)
            .union(Capabilities::DEMAND_PAGING)
    };

    fn set_mapped(page: usize, mapped: bool) -> bool {
        paging::set_mapped(page, mapped)
    }

    fn is_mapped(page: usize) -> bool {
        paging::is_mapped(page)
    }

    fn walk(addr: usize) -> [Option<pages::Step>; 4] {
        paging::walk(addr)
    }

    /// Read what GRUB and the firmware left, then set up as `Q35` does. The memory `_start`
    /// doesn't clear (the heap and the task stacks) is cleared here: unlike QEMU's, a real
    /// machine's RAM doesn't start out zero.
    fn init() {
        traps::init();
        HAS_SERIAL.store(init_serial(), Ordering::Relaxed);
        // SAFETY: `_start` stored what the loader passed, and the boot information is
        // mapped (GRUB puts it below 4 GiB) and outside the kernel.
        let (magic, address) = unsafe { (read_volatile(&raw const green_tea_boot_magic), green_tea_boot_info) };
        assert_eq!(magic, BOOT_MAGIC, "not booted by a Multiboot2 loader");
        let info = unsafe { Info::from_addr(address as usize) }.expect("bad Multiboot2 information");

        init_screen(&info);
        let test = info.arg("test").unwrap_or("").as_bytes();
        let len = test.len().min(16);
        // SAFETY: at boot, on the only CPU.
        unsafe { core::ptr::copy_nonoverlapping(test.as_ptr(), (&raw mut TEST).cast::<u8>(), len) };
        TEST_LEN.store(len, Ordering::Relaxed);

        let kernel = (&raw const __heap_start) as u64;
        RAM_END.store(info.free_end(kernel).expect("the kernel isn't in free RAM") as usize, Ordering::Relaxed);
        TRAMPOLINE_FREE.store(info.free_end(TRAMPOLINE_PAGE).is_some_and(|end| end >= TRAMPOLINE_PAGE + 4096), Ordering::Relaxed);

        let acpi = info.rsdp().and_then(|rsdp| Acpi::new(Identity4G, rsdp));
        TSC_PER_MS.store(measure_tsc(acpi.as_ref()), Ordering::Relaxed);
        if let Some(address) = acpi.as_ref().and_then(|a| a.lapic_address()) {
            set_lapic_base(address);
            paging::map_device(address as usize, 0x1000).unwrap_or_else(|e| panic!("local APIC: {e}"));
        }
        enable_x2apic_if_available();
        init_cpus(acpi.as_ref());
        if let Some(header) = acpi.as_ref().and_then(Acpi::dsdt_header) {
            let table_id = u64::from_le_bytes([
                header[16], header[17], header[18], header[19], header[20], header[21], header[22], header[23],
            ]);
            DSDT_TABLE_ID.store(table_id, Ordering::Relaxed);
            DSDT_LENGTH.store(u32::from_le_bytes([header[4], header[5], header[6], header[7]]), Ordering::Relaxed);
            DSDT_CHECKSUM.store(header[9], Ordering::Relaxed);
        }

        // SAFETY: the linker's symbols bound the heap and the stack pool, which nothing
        // uses yet; the boot stack is below them.
        unsafe {
            let (start, end) = (&raw const __heap_start as *mut u8, &raw const __kernel_end as usize);
            core::ptr::write_bytes(start, 0, end - start as usize);
        }
        paging::enable_guard_pages();
        paging::unmap_heap();
        if test == b"dma" {
            let acpi = acpi.as_ref().expect("DMA proof requires ACPI");
            let (ecam_base, buses) = acpi.ecam().expect("DMA proof requires an ECAM window");
            let ecam_base = usize::try_from(ecam_base).expect("ECAM base must fit in the kernel address space");
            let ecam_bytes = (usize::from(*buses.end()) - usize::from(*buses.start()) + 1) * 1024 * 1024;
            paging::map_device(ecam_base, ecam_bytes).expect("could not map ECAM for DMA proof");
            let dmar = acpi.dmar().expect("DMAR table is malformed").expect("DMA proof requires DMAR");
            super::vtd::run_edu_dma_test(Ecam(ecam_base), buses, &dmar)
                .unwrap_or_else(|error| panic!("VT-d EDU proof failed: {error}"));
        } else {
            init_usb(acpi.as_ref());
            init_input_routes(acpi.as_ref());
        }
    }

    /// The first call turns the input interrupts on. A machine without an IO APIC is polled.
    fn input_event() -> Option<&'static Event> {
        let available = with_input_setup(|| {
            if !INPUT_STARTED.load(Ordering::Acquire) {
                INPUT_AVAILABLE.store(start_input_interrupts(), Ordering::Release);
                INPUT_STARTED.store(true, Ordering::Release);
            }
            INPUT_AVAILABLE.load(Ordering::Acquire)
        });
        available.then_some(&INPUT)
    }

    /// Halt until an interrupt, with a timer set in case none comes. `sti` takes effect
    /// after the next instruction, so an interrupt can't slip in before the `hlt`.
    fn wait_for_interrupt() {
        // SAFETY: only `init` writes USB, before this can be called.
        let usb = unsafe { (&raw const USB).as_ref() }.is_some_and(Option::is_some);
        let wait = if usb { BACKUP_USB_MS } else { BACKUP_MS };
        Self::set_deadline(rdtsc() + wait * Self::ticks_per_ms());
        HALTS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: handlers save everything, and the scheduler is ready for them to run here.
        unsafe { asm!("sti", "hlt", "cli", options(nomem, nostack)) };
        Self::set_deadline(u64::MAX);
    }

    fn putc(byte: u8) {
        if HAS_SERIAL.load(Ordering::Relaxed) {
            Ns16550Port(COM1).putc(byte);
        }
        if !TEXT_BUSY.swap(true, Ordering::Acquire) {
            // SAFETY: TEXT_BUSY is ours, and `init_screen` is done or hasn't begun.
            if let Some(text) = unsafe { (&raw mut TEXT).as_mut() }.and_then(Option::as_mut) {
                text.put(byte);
            }
            TEXT_BUSY.store(false, Ordering::Release);
        }
    }

    fn getc() -> Option<u8> {
        if HAS_SERIAL.load(Ordering::Relaxed)
            && let Some(byte) = Ns16550Port(COM1).getc()
        {
            return Some(byte);
        }
        if KEYBOARD_BUSY.swap(true, Ordering::Acquire) {
            return None;
        }
        // SAFETY: KEYBOARD_BUSY is ours.
        let usb = unsafe { (&raw mut USB).as_mut() }.and_then(Option::as_mut).and_then(Xhci::poll);
        // SAFETY: KEYBOARD_BUSY is ours.
        let byte = usb.or_else(|| {
            if KEYBOARD_OWNER.load(Ordering::Acquire) == KERNEL_KEYBOARD_OWNER {
                unsafe { (&raw mut KEYBOARD).as_mut() }.and_then(Keyboard::getc)
            } else {
                None
            }
        });
        KEYBOARD_BUSY.store(false, Ordering::Release);
        byte
    }

    fn user_i8042_byte() -> Result<Option<u8>, &'static str> {
        if Self::cpu() != 0 || KEYBOARD_OWNER.load(Ordering::Acquire) != USER_KEYBOARD_OWNER {
            return Err("the user i8042 broker is not owned by this process");
        }
        Ok(pop_user_key())
    }

    /// The TSC, which runs at a constant rate on any recent CPU.
    fn ticks() -> u64 {
        rdtsc()
    }

    fn ticks_per_ms() -> u64 {
        TSC_PER_MS.load(Ordering::Relaxed)
    }

    fn halt() -> ! {
        loop {
            // SAFETY: waits for an interrupt.
            unsafe { asm!("hlt") };
        }
    }

    /// This CPU's position in the MADT's list.
    fn cpu() -> usize {
        let id = apic_id();
        let count = CPU_COUNT.load(Ordering::Acquire);
        APIC_IDS[..count].iter().position(|slot| slot.load(Ordering::Relaxed) == id).unwrap_or(0)
    }

    fn start_cpu(cpu: usize, stack_top: usize) -> Result<(), &'static str> {
        if cpu >= CPU_COUNT.load(Ordering::Acquire) {
            return Err("no such CPU");
        }
        if !TRAMPOLINE_FREE.load(Ordering::Relaxed) {
            return Err("the firmware is using the page other CPUs start in");
        }
        wake_cpu(APIC_IDS[cpu].load(Ordering::Relaxed), stack_top);
        Ok(())
    }

    fn ram_end() -> Option<usize> {
        Some(RAM_END.load(Ordering::Relaxed))
    }

    /// The end of the free range of GRUB's memory map that the kernel is in, which `init`
    /// read; `_start` maps the first 4 GiB, so the free RAM ends there at the latest.
    fn free_ram_end(from: usize) -> usize {
        let end = RAM_END.load(Ordering::Relaxed);
        assert!(from < end, "{from:#x} isn't in the free RAM the kernel is in, which ends at {end:#x}");
        end.min(4 << 30)
    }

    fn display() -> Result<Framebuffer, &'static str> {
        // SAFETY: only `init` writes it, before this can be called.
        let Some(fb) = (unsafe { (&raw const SCREEN).read() }) else {
            // A machine can run without a screen, so the demos draw into plain memory.
            crate::println!("framebuffer: none usable, drawing to memory");
            let pixels = (&raw mut OFFSCREEN).cast::<u32>();
            // SAFETY: a static of this shape, and every call shares the one set of pixels.
            return Ok(unsafe { Framebuffer::new(pixels, OFFSCREEN_W, OFFSCREEN_H, OFFSCREEN_W) });
        };
        crate::println!("framebuffer: {}x{} XRGB8888", fb.width(), fb.height());
        Ok(fb)
    }

    fn test_name(name: &mut [u8]) -> usize {
        let len = TEST_LEN.load(Ordering::Relaxed).min(name.len());
        // SAFETY: only `init` writes it, before this can be called.
        unsafe { core::ptr::copy_nonoverlapping((&raw const TEST).cast::<u8>(), name.as_mut_ptr(), len) };
        len
    }
}
