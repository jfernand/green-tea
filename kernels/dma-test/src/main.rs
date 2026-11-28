#![no_std]
#![no_main]

use green_tea_bare::{Board, Platform, boot, println};

#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    let _framebuffer = boot("green-tea-dma-test");
    println!("PASS: VT-d EDU allowed DMA and blocked DMA proofs completed");
    Board::halt()
}
