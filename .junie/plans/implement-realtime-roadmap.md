---
sessionId: session-261124-183326-1f6n
---

# Requirements

### Direction
Build three composable configurations from shared components in the existing workspace:
- **Green Tea:** small embedded-oriented systems with lightweight tasks, including machines without an MMU. Tasks sharing an address space are not isolated processes.
- **Black Tea:** hardware-protected processes and isolated drivers; DMA-capable drivers require separately enforced DMA isolation where supported.
- **White Tea:** bounded realtime behavior under explicit platform and workload assumptions. It can be combined with Green or Black where the requisite capabilities exist.

### Scope and acceptance
- Start with honest capability and memory-region foundations; keep existing images and build commands working. Assemble configurations at build time, rather than choosing an OS at boot.
- Provide in-kernel and user-space driver deployments without assuming that existing privileged drivers are automatically safe in user mode. Demonstrate protected execution with an x86_64 QEMU 8042 driver whose hardware access is mediated by the kernel.
- Develop the full roadmap in milestones: shared capabilities and memory, protected processes and drivers, DMA/IOMMU protection, and the existing realtime phases. Unsupported operations and configurations must fail explicitly; an identity/no-MMU backend must not claim guard pages, protected address spaces or DMA isolation.
- Keep `realtime.md`'s laptop gates: the countdown and deadline images exist, but their comparable results are still unreviewed. Host/QEMU results are regression evidence only; no latency target or phase pass without adequate physical evidence. SMIs preclude a hard bound on this laptop.
- Preserve one repository and Cargo workspace, historical teaching images and package names. A microcontroller port, general UVM implementation, desktop OS, full USB mass-storage stack and USB result collection are separate future projects, not prerequisites for the initial capability milestone.

# Technical Design

### Existing boundaries
- `Cargo.toml` has one workspace; `green-tea-arch` provides privileged-context switching, `allocators/*` supplies independent allocators, and `schedulers/{coop,preempt}` already separate runtimes from images. `green-tea-bare/src/platform/mod.rs` statically selects `Board` and exposes `Platform`/`TimerInterrupt`.
- `green-tea-bare/src/pages.rs` handles only an identity-mapped heap, not virtual address spaces; `stack.rs` depends on `GUARD_PAGES`. AArch64 currently runs without the MMU. Some `Platform` defaults silently report mappings as present: these are not evidence of access protection.
- `drivers/i8042/src/lib.rs` has a reusable scan-code `Decoder` but its `Keyboard` uses privileged port I/O. `green-tea-bare/src/platform/x86_64/pc.rs` owns input and xHCI setup. Existing xHCI DMA assumes identity-mapped memory; `green-tea-bare/src/event.rs` is a flag, not process IPC.
- `kernels/latency` implements countdown and capability-checked deadline measurement; no protected processes, IOMMU isolation or realtime scheduler exist yet.

### Architecture and contracts
```mermaid
graph LR
  Image[Build-time image profile] --> Runtime[Task or process runtime]
  Image --> RT[Optional realtime policy]
  Runtime --> Core[Shared memory and device contracts]
  RT --> Runtime
  Core --> Board[Board capability backends]
  KernelDriver[In-kernel driver] --> Board
  UserDriver[Protected driver] --> Broker[Kernel device broker]
  Broker --> Board
  Board --> Hardware[CPU and devices]
```
- Profiles select a Green task runtime or Black protected-process runtime and can add White policy; capabilities are also checked against actual hardware at boot. White is not a synonym for Black, and unsupported combinations fail at build time where known or at startup otherwise. Keep the existing `Board`/trait convention; do not create three duplicated kernels or claim every combination is immediately implemented.
- Introduce small `no_std` capabilities and physical-region contracts for owned ranges, residency and explicitly requested permissions. Specify alignment, checked bounds, ownership/lifetime and errors such as `Unsupported`, `InvalidRange` and `OutOfMemory`; do not expose safe raw-memory dereference without a valid ownership contract. Hardware capabilities are not authorization tokens.
- Identity/no-MMU memory manages real RAM and can represent already-resident memory, but returns `Unsupported` for operations that demand unavailable protection or translation. Separate optional MMU/MPU capabilities from the common region API; MPU support remains future work unless a real backend is implemented. Adapt existing heap/stack users incrementally and preserve their current behavior; do not turn an always-mapped `set_mapped` default into a fictitious guard or permission guarantee.
- Black's first x86_64 proof requires separate user mappings and privilege transitions, user/kernel trap frames, page tables and TLB handling, controlled system calls, process fault cleanup, and a distinct kernel stack. Deny user access to kernel mappings and privileged I/O by default; validate user buffers, ranges and authorization on every mediated request. A process fault terminates that process without compromising the kernel or another process.
- Give the 8042 user driver only narrowly scoped kernel-mediated controller operations and IRQ notifications, with a bounded input message path to the existing shell or a small test client. Restrict operations and commands, not just port numbers, since keyboard and mouse share the controller. Reuse `Decoder` as protocol logic; kernel mode retains the existing PC input fallback. Define ownership, interrupt acknowledgement, lost-wakeup handling and cleanup on driver failure, and prevent concurrent kernel/user control of the same controller. Restart is a demonstration, not an isolation prerequisite.
- DMA isolation is independent of CPU address-space isolation: restrict devices to kernel-owned, explicitly mapped DMA buffers through an enabled IOMMU domain and verified device assignment, with mapping revocation and quiescence on teardown. Fail closed if enforcement, isolation groups or safe assignment cannot be established; do not claim a protected xHCI driver merely because it runs in user mode.
- White keeps the existing approved fixed-priority design: host-testable bounded policy in `schedulers/rt` and bare runtime in `schedulers/rt-bare`; per-priority FIFO/bitmap selection, preallocated contexts, a bounded timer heap, direct switching, interrupt-safe state transitions, and transitive priority inheritance. Timer expiry batches and inheritance propagation are bounded, not claimed constant time. Admission uses checked fixed-priority response-time analysis with declared execution, blocking and interference bounds for independent, single-CPU constrained-deadline tasks; unsupported or inconclusive sets are rejected. Black+White is a later integration milestone, not an automatic consequence of each feature separately.

### File structure and dependencies
- Evolve `Cargo.toml`, `green-tea-bare/src/{platform,pages,stack}.rs`, `allocators/kmem`, and `README.md` with a small shared `no_std` capability/region layer and board adapters; register any new crates as workspace members without breaking current image package names.
- Add focused protected-process, kernel-broker and DMA/IOMMU modules or crates alongside `green-tea-bare`; add an x86_64 protected-process demonstration image under `kernels/` and an 8042 user-driver component alongside `drivers/i8042`. Keep the initial ABI minimal and bounded; do not make a generic framework ahead of demonstrated needs.
- Retain `kernels/latency`; add `schedulers/rt`, `schedulers/rt-bare` and `kernels/rt` for White. Extend `green-tea-bare/src/{platform/x86_64,cpus,pages}.rs`, `drivers/{pci,nvme,xhci}`, and `xtask/src/kernel.rs` as each demonstrated capability requires. Document configuration composition, deployment variants, limitations and roadmap status in `README.md` and `realtime.md`.

### Risks and boundaries
- Existing identity-mapped page tables and cooperative contexts are not suitable as protected user spaces unchanged. CPU privilege, device permissions, interrupt ownership, DMA and fault containment must all be checked independently.
- True microcontroller and MPU support needs a future concrete target; the current AArch64 MMU-off board is a useful identity-backend check, not proof of a microcontroller port. Isolation or timing guarantees on other targets require their own backends and evidence.
- xHCI device multiplexing, USB mass storage, filesystems and result capture are deferred; the laptop timer comparison remains pending. Firmware SMIs, device behavior and the measurement method limit realtime claims.

# Testing

### Validation
- Host-test capability requests, region ownership, range/overflow/alignment errors, unsupported operations and profile compatibility. Run `cargo test` and the existing coop, preempt, shell, allocator and PC input workloads; check image builds for x86_64, riscv64 and AArch64 as applicable.
- In x86_64 QEMU, demonstrate user entry and syscalls; attempt user access to kernel memory, ungranted ports and another process's pages; verify fault containment, cleanup and another task's continued execution. Exercise driver input, denied hardware access, interrupt races and driver failure, plus unchanged in-kernel input fallback.
- Test DMA domain ownership, bounds and teardown with fake backends, then use an IOMMU-enabled QEMU device to verify allowed DMA succeeds and disallowed DMA is blocked or faults; never test destructive writes to the Lexar. Missing hardware isolation must yield a clear unsupported result.
- Host-test realtime queue ordering, timers, wake races, bounded capacity, inheritance and admission overflow; QEMU-test interrupt acknowledgements, fault accounting, core handoff and existing platform regressions. For Black+White, test protected realtime wakeups and account for IPC and interrupt overhead rather than inheriting a guarantee by composition.

### Physical realtime gates
The user supplies laptop evidence for each existing phase: baseline and comparable countdown/deadline histograms, priority/key wakeup, inversion and interrupt-off duration, device completions, realtime fault counts, isolated-core comparison, and admission/deadline-miss reporting. Document build mode, board, sample counts and output capture. Record unsupported hardware and failed comparisons; QEMU timings and unexplained TSC gaps are not hardware guarantees or proof of SMIs.

# Delivery Steps

### ✓ Step 1: Establish build-time profiles and honest capabilities
Existing images build against explicit board capabilities and the three-line composition is documented.

- Add small `no_std` capability contracts and static profile selection following `green-tea-bare/src/platform/mod.rs`; reject unavailable guarantees rather than reporting them as supported.
- Describe Green, Black and additive White configurations in `README.md`, distinguishing implemented from future combinations.
- Host-test capability/profile validation and run existing image builds and host tests without changing their public commands.

### ✓ Step 2: Introduce shared physical-region management
Green tasks can use shared region contracts without requiring an MMU or pretending to have protection.

- Add checked owned-range, residency and permission-request contracts with explicit unsupported errors; use `allocators/kmem` where appropriate.
- Adapt the heap and stack interfaces in `green-tea-bare` incrementally; preserve demand paging and guard behavior on current boards, and always-mapped behavior on AArch64.
- Test alignment, overflow, lifetime/ownership and unsupported protection; run allocator and task workloads across existing targets.

### ✓ Step 3: Demonstrate protected x86_64 processes
An x86_64 QEMU image enters a user process and contains the tested user faults.

- Build isolated page tables, user/kernel mappings, privilege transitions, trap frames, kernel stacks, syscall validation and process fault cleanup in the bare-metal layer.
- Register the demonstration in `xtask`; retain teaching schedulers and kernel images unchanged.
- Verify permitted syscalls and user execution, denied kernel or other-process memory access, fault containment and continued execution of another process.

### ✓ Step 4: Run an isolated 8042 driver
A protected 8042 driver delivers input through a kernel-mediated interface while the in-kernel path remains available.

- Reuse the `drivers/i8042` decoder; add authorized controller operations with command filtering, IRQ delivery and bounded input messaging to a client.
- Define exclusive device ownership and safe interrupt acknowledgement, wakeups and teardown; retain the `pc.rs` in-kernel input fallback.
- Test keyboard input, denied ports, process crash and cleanup, race handling and existing PC shell input in QEMU.

### * Step 5: Enforce DMA isolation
A DMA-capable device can be assigned only when an IOMMU enforces its explicitly mapped buffers.

- Add verified device/domain ownership, bounded DMA mappings, IOMMU capability detection, invalidation and quiescent revocation; reject unsafe or unsupported assignments.
- Keep DMA isolation separate from CPU mappings and do not claim the existing xHCI driver is user-safe.
- Test failure and teardown using fake backends; validate permitted and forbidden DMA with an IOMMU-enabled QEMU test device.

### ✓ Step 6: Deliver White Tea scheduling and locks
A preallocated fixed-priority realtime runtime supports timed wakeups and priority-inheriting locks.

- Preserve the `kernels/latency` countdown/deadline implementation and pending separate physical gates; request comparable laptop evidence before choosing a latency target.
- Add host-tested policy in `schedulers/rt`, bare runtime in `schedulers/rt-bare` and a `kernels/rt` image; implement bounded queues, timers, direct switches and wakeup-safe input.
- Implement transitive priority inheritance and interrupt-off duration instrumentation; test scheduling, race and inversion scenarios in QEMU and document the laptop checks.

### ! Step 7: Complete realtime resource and admission milestones
White Tea demonstrates interrupt-driven devices, resident memory, isolated-core execution and conditional deadline analysis.

- Add PCI interrupt routing and bounded NVMe/xHCI completions with device/APIC acknowledgement and polled fallbacks; test fake registers and QEMU races.
- Prefault and retain realtime task memory, count task-context faults, and add CPU-local scheduling, dedicated-core selection and bounded cross-core handoff.
- Implement checked constrained-deadline fixed-priority admission and deadline-miss reporting; test feasible, rejected and overflow cases.
- Integrate protected-process dispatch and bounded IRQ/IPC handoff with the White runtime; include their costs in Black+White timing assumptions and test both Green+White and Black+White in QEMU.
- Document per-phase laptop gates, reported failures and hardware/firmware limits in `realtime.md`.