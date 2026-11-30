//! A flattened device tree: the description of the machine that firmware leaves in memory
//! on riscv64 and aarch64. A 40-byte header, a list of reserved ranges, then the tree
//! itself as a stream of tokens: a node begins, it has properties, it ends. Every number
//! is big-endian. We read where the RAM is, and which parts of it are not ours.
//!
//! The format is the Devicetree Specification's, chapter 5.

#![no_std]

/// The header's first word.
pub const MAGIC: u32 = 0xd00d_feed;

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;

/// A device tree, as bytes.
#[derive(Clone, Copy)]
pub struct Fdt<'a>(&'a [u8]);

/// A range of physical addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub base: u64,
    pub len: u64,
}

impl Region {
    fn end(&self) -> u64 {
        self.base.saturating_add(self.len)
    }
}

/// What the walk of the tree finds, in order.
enum Token<'a> {
    Begin(&'a [u8]),
    Prop(&'a [u8], &'a [u8]),
    End,
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// A number of `cells` 32-bit cells: one or two of them.
fn cells_at(b: &[u8], at: usize, cells: usize) -> Option<u64> {
    match cells {
        1 => u32_at(b, at).map(u64::from),
        2 => u64_at(b, at),
        _ => None,
    }
}

/// The ranges in a `reg` property, each an address of `address` cells and a size of `size`.
fn regs(value: &[u8], address: usize, size: usize, f: &mut impl FnMut(Region)) -> Option<()> {
    let entry = (address + size) * 4;
    if entry == 0 || !value.len().is_multiple_of(entry) {
        return None;
    }
    for e in value.chunks_exact(entry) {
        f(Region { base: cells_at(e, 0, address)?, len: cells_at(e, address * 4, size)? });
    }
    Some(())
}

/// A string property's value without its terminating NUL.
fn string(value: &[u8]) -> &[u8] {
    value.strip_suffix(&[0]).unwrap_or(value)
}

/// A node's name without its unit address: `memory` for `memory@80000000`.
fn base_name(name: &[u8]) -> &[u8] {
    name.split(|&b| b == b'@').next().unwrap_or(name)
}

impl<'a> Fdt<'a> {
    /// The tree in `bytes`, which start with its header. `None` if the magic number is
    /// wrong, or the sizes the header gives don't fit.
    pub fn new(bytes: &'a [u8]) -> Option<Fdt<'a>> {
        if u32_at(bytes, 0)? != MAGIC {
            return None;
        }
        let total = u32_at(bytes, 4)? as usize;
        let fdt = Fdt(bytes.get(..total)?);
        // Version 16 is the oldest whose layout this reads; 17 is what QEMU writes.
        if fdt.header(24)? < 16 || fdt.header(8)? as usize >= total || fdt.header(12)? as usize > total {
            return None;
        }
        Some(fdt)
    }

    /// # Safety
    /// `addr` must be the address of a device tree, mapped and unchanged for `'a`.
    pub unsafe fn from_addr(addr: usize) -> Option<Fdt<'a>> {
        // SAFETY: the caller's promise. The first two words are the magic number and the
        // total size, and the size is read only after the magic number matches.
        unsafe {
            let header = core::slice::from_raw_parts(addr as *const u8, 8);
            if u32_at(header, 0)? != MAGIC {
                return None;
            }
            let total = u32_at(header, 4)? as usize;
            Fdt::new(core::slice::from_raw_parts(addr as *const u8, total))
        }
    }

    /// How many bytes the tree takes, from its first.
    pub fn total_size(&self) -> usize {
        self.0.len()
    }

    /// The header's word at byte `at`.
    fn header(&self, at: usize) -> Option<u32> {
        u32_at(self.0, at)
    }

    /// The name at `offset` in the strings block, where property names are kept.
    fn name(&self, offset: u32) -> Option<&'a [u8]> {
        let strings = self.0.get(self.header(12)? as usize..)?;
        let from = strings.get(offset as usize..)?;
        Some(&from[..from.iter().position(|&b| b == 0)?])
    }

    /// Call `f` with each token of the tree, in order, until the end token.
    fn walk(&self, mut f: impl FnMut(Token<'a>) -> Option<()>) -> Option<()> {
        let b = self.0;
        let mut at = self.header(8)? as usize;
        loop {
            let token = u32_at(b, at)?;
            at += 4;
            match token {
                BEGIN_NODE => {
                    let rest = b.get(at..)?;
                    let len = rest.iter().position(|&c| c == 0)?;
                    f(Token::Begin(&rest[..len]))?;
                    at = (at + len + 1 + 3) & !3;
                }
                PROP => {
                    let (len, name) = (u32_at(b, at)? as usize, u32_at(b, at + 4)?);
                    let value = b.get(at + 8..(at + 8).checked_add(len)?)?;
                    f(Token::Prop(self.name(name)?, value))?;
                    at = (at + 8 + len + 3) & !3;
                }
                END_NODE => f(Token::End)?,
                NOP => {}
                END => return Some(()),
                _ => return None,
            }
        }
    }

    /// Call `f` with each range of RAM: the `reg` of every node under the root whose
    /// `device_type` is `memory`. `None` if the tree is malformed.
    pub fn memory(&self, mut f: impl FnMut(Region)) -> Option<()> {
        // The root's #address-cells and #size-cells say how its children's `reg` is laid
        // out; when absent they are 2 and 1. A node's properties come before its children,
        // so both are known by the time a child is read.
        let (mut address, mut size) = (2, 1);
        let mut depth = 0;
        let (mut is_memory, mut reg): (bool, Option<&[u8]>) = (false, None);
        self.walk(|token| {
            match token {
                Token::Begin(_) => {
                    depth += 1;
                    if depth == 2 {
                        (is_memory, reg) = (false, None);
                    }
                }
                Token::Prop(name, value) if depth == 1 => match name {
                    b"#address-cells" => address = u32_at(value, 0)? as usize,
                    b"#size-cells" => size = u32_at(value, 0)? as usize,
                    _ => {}
                },
                // `device_type` may come before `reg` or after it: QEMU writes both orders.
                Token::Prop(b"device_type", value) if depth == 2 => is_memory = string(value) == b"memory",
                Token::Prop(b"reg", value) if depth == 2 => reg = Some(value),
                Token::Prop(..) => {}
                Token::End => {
                    if depth == 2 && is_memory {
                        regs(reg.unwrap_or(&[]), address, size, &mut f)?;
                    }
                    depth -= 1;
                }
            }
            Some(())
        })
    }

    /// Call `f` with each range that is not the kernel's to use: the header's list of
    /// reserved ranges, and the `reg` of every child of `/reserved-memory`. A child of it
    /// with no `reg` asks for space anywhere, and has none yet: it is skipped. `None` if the
    /// tree is malformed.
    pub fn reserved(&self, mut f: impl FnMut(Region)) -> Option<()> {
        let mut at = self.header(16)? as usize;
        loop {
            let r = Region { base: u64_at(self.0, at)?, len: u64_at(self.0, at + 8)? };
            if r == (Region { base: 0, len: 0 }) {
                break;
            }
            f(r);
            at += 16;
        }
        // /reserved-memory has #address-cells and #size-cells of its own for its children.
        let (mut address, mut size) = (2, 1);
        let mut depth = 0;
        let mut inside = false;
        self.walk(|token| {
            match token {
                Token::Begin(name) => {
                    depth += 1;
                    if depth == 2 {
                        inside = base_name(name) == b"reserved-memory";
                    }
                }
                Token::Prop(name, value) if inside && depth == 2 => match name {
                    b"#address-cells" => address = u32_at(value, 0)? as usize,
                    b"#size-cells" => size = u32_at(value, 0)? as usize,
                    _ => {}
                },
                Token::Prop(b"reg", value) if inside && depth == 3 => regs(value, address, size, &mut f)?,
                Token::Prop(..) => {}
                Token::End => {
                    if depth == 2 {
                        inside = false;
                    }
                    depth -= 1;
                }
            }
            Some(())
        })
    }

    /// The end of the free RAM from `addr` up: the end of the range of RAM that `addr` is
    /// in, or the start of the first reserved range above `addr` in it, whichever is lower.
    /// `None` if `addr` isn't in RAM, if it is in a reserved range, or if the tree is
    /// malformed.
    pub fn free_end(&self, addr: u64) -> Option<u64> {
        let mut end = None;
        self.memory(|r| {
            if (r.base..r.end()).contains(&addr) {
                end = Some(r.end());
            }
        })?;
        let mut end = end?;
        let mut taken = false;
        self.reserved(|r| {
            if (r.base..r.end()).contains(&addr) {
                taken = true;
            } else if (addr..end).contains(&r.base) {
                end = r.base;
            }
        })?;
        (!taken).then_some(end)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// A device tree written token by token, as a compiler of device tree sources would.
    #[derive(Default)]
    struct Tree {
        structure: Vec<u8>,
        strings: Vec<u8>,
        reserved: Vec<(u64, u64)>,
    }

    impl Tree {
        fn begin(mut self, name: &str) -> Tree {
            self.structure.extend(BEGIN_NODE.to_be_bytes());
            self.structure.extend(name.as_bytes());
            self.structure.push(0);
            self.pad();
            self
        }

        fn prop(mut self, name: &str, value: &[u8]) -> Tree {
            let offset = self.strings.len() as u32;
            self.strings.extend(name.as_bytes());
            self.strings.push(0);
            self.structure.extend(PROP.to_be_bytes());
            self.structure.extend((value.len() as u32).to_be_bytes());
            self.structure.extend(offset.to_be_bytes());
            self.structure.extend(value);
            self.pad();
            self
        }

        fn cells(self, name: &str, cells: &[u32]) -> Tree {
            let value: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
            self.prop(name, &value)
        }

        fn end(mut self) -> Tree {
            self.structure.extend(END_NODE.to_be_bytes());
            self
        }

        fn reserve(mut self, base: u64, len: u64) -> Tree {
            self.reserved.push((base, len));
            self
        }

        fn pad(&mut self) {
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            self.structure.extend(END.to_be_bytes());
            let rsv = 40;
            let structure = rsv + (self.reserved.len() + 1) * 16;
            let strings = structure + self.structure.len();
            let total = strings + self.strings.len();
            let mut out = Vec::new();
            for word in [MAGIC, total as u32, structure as u32, strings as u32, rsv as u32, 17, 16, 0] {
                out.extend(word.to_be_bytes());
            }
            out.extend((self.strings.len() as u32).to_be_bytes());
            out.extend((self.structure.len() as u32).to_be_bytes());
            for (base, len) in self.reserved.iter().chain([&(0, 0)]) {
                out.extend(base.to_be_bytes());
                out.extend(len.to_be_bytes());
            }
            out.extend(self.structure);
            out.extend(self.strings);
            out
        }
    }

    /// A root with two cells of address and two of size, as QEMU's `virt` machines have.
    fn root() -> Tree {
        Tree::default().begin("").cells("#address-cells", &[2]).cells("#size-cells", &[2])
    }

    fn memory_of(bytes: &[u8]) -> Vec<Region> {
        let mut found = Vec::new();
        Fdt::new(bytes).unwrap().memory(|r| found.push(r)).unwrap();
        found
    }

    fn reserved_of(bytes: &[u8]) -> Vec<Region> {
        let mut found = Vec::new();
        Fdt::new(bytes).unwrap().reserved(|r| found.push(r)).unwrap();
        found
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn reads_the_memory_node_of_qemus_riscv64_virt() {
        // What `qemu-system-riscv64 -machine virt,dumpdtb=... -m 128M -smp 4` writes.
        let bytes = include_bytes!("qemu-virt-riscv64.dtb");
        assert_eq!(memory_of(bytes), [Region { base: 0x8000_0000, len: 128 * MIB }]);
        assert_eq!(reserved_of(bytes), []);
        assert_eq!(Fdt::new(bytes).unwrap().total_size(), bytes.len());
    }

    #[test]
    fn device_type_may_come_after_reg() {
        let bytes = root()
            .begin("memory@40000000")
            .cells("reg", &[0, 0x4000_0000, 0, 0x800_0000])
            .prop("device_type", b"memory\0")
            .end()
            .end()
            .finish();
        assert_eq!(memory_of(&bytes), [Region { base: 0x4000_0000, len: 128 * MIB }]);
    }

    #[test]
    fn reads_every_range_of_every_memory_node_in_the_roots_cells() {
        let bytes = Tree::default()
            .begin("")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[1])
            .begin("memory@0")
            .prop("device_type", b"memory\0")
            .cells("reg", &[0, 0, 0x1000, 0, 0x10_0000, 0x2000])
            .end()
            .begin("memory@100000000")
            .prop("device_type", b"memory\0")
            .cells("reg", &[1, 0, 0x4000])
            .end()
            .end()
            .finish();
        let want = [
            Region { base: 0, len: 0x1000 },
            Region { base: 0x10_0000, len: 0x2000 },
            Region { base: 0x1_0000_0000, len: 0x4000 },
        ];
        assert_eq!(memory_of(&bytes), want);
    }

    #[test]
    fn only_nodes_of_type_memory_under_the_root_are_ram() {
        let bytes = root()
            .begin("flash@0")
            .cells("reg", &[0, 0, 0, 0x100_0000])
            .end()
            .begin("soc")
            .begin("memory@9000000")
            .prop("device_type", b"memory\0")
            .cells("reg", &[0, 0x900_0000, 0, 0x1000])
            .end()
            .end()
            .begin("memory@80000000")
            .prop("device_type", b"memory\0")
            .cells("reg", &[0, 0x8000_0000, 0, 0x800_0000])
            .end()
            .end()
            .finish();
        assert_eq!(memory_of(&bytes), [Region { base: 0x8000_0000, len: 128 * MIB }]);
    }

    #[test]
    fn reserved_ranges_come_from_the_header_and_from_reserved_memory() {
        // OpenSBI reserves its own code and data this way; a child with only a size has
        // no address yet.
        let bytes = root()
            .reserve(0x8700_0000, 0x1_0000)
            .begin("reserved-memory")
            .cells("#address-cells", &[1])
            .cells("#size-cells", &[1])
            .begin("mmode_resv0@80000000")
            .cells("reg", &[0x8000_0000, 0x4_0000])
            .end()
            .begin("pool")
            .cells("size", &[0x10_0000])
            .end()
            .end()
            .finish();
        let want = [Region { base: 0x8700_0000, len: 0x1_0000 }, Region { base: 0x8000_0000, len: 0x4_0000 }];
        assert_eq!(reserved_of(&bytes), want);
    }

    #[test]
    fn free_ram_ends_at_the_first_reservation_above_the_address() {
        let bytes = root()
            .reserve(0x8700_0000, 0x1_0000)
            .begin("memory@80000000")
            .prop("device_type", b"memory\0")
            .cells("reg", &[0, 0x8000_0000, 0, 0x800_0000])
            .end()
            .begin("reserved-memory")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[2])
            .begin("mmode_resv0@80000000")
            .cells("reg", &[0, 0x8000_0000, 0, 0x4_0000])
            .end()
            .end()
            .end()
            .finish();
        let fdt = Fdt::new(&bytes).unwrap();
        assert_eq!(fdt.free_end(0x80a0_0000), Some(0x8700_0000));
        assert_eq!(fdt.free_end(0x8701_0000), Some(0x8800_0000));
        assert_eq!(fdt.free_end(0x8000_1000), None, "inside OpenSBI's reservation");
        assert_eq!(fdt.free_end(0x8800_0000), None, "past the end of RAM");
    }

    #[test]
    fn rejects_a_wrong_magic_number_and_a_short_tree() {
        let bytes = root().end().finish();
        assert!(Fdt::new(&bytes).is_some());
        let mut wrong = bytes.clone();
        wrong[0] = 0;
        assert!(Fdt::new(&wrong).is_none());
        assert!(Fdt::new(&bytes[..bytes.len() - 1]).is_none());
    }

    #[test]
    fn a_reg_that_is_not_whole_entries_is_malformed() {
        let bytes = root()
            .begin("memory@0")
            .prop("device_type", b"memory\0")
            .cells("reg", &[0, 0, 0])
            .end()
            .end()
            .finish();
        assert!(Fdt::new(&bytes).unwrap().memory(|_| {}).is_none());
    }
}
