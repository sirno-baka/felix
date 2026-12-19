//! Pack userspace BGRX pixels for the firmware-selected framebuffer format.
pub fn copy_bgrx_row(src: &[u8], dst: &mut [u8], bpp: u8) {
    let bytespp = match bpp {
        15 | 16 => 2,
        24 => 3,
        32 => 4,
        _ => return,
    };
    for (pixel, out) in src.chunks_exact(4).zip(dst.chunks_exact_mut(bytespp)) {
        match bpp {
            15 | 16 => {
                let b = pixel[0] as u16;
                let g = pixel[1] as u16;
                let r = pixel[2] as u16;
                let value = if bpp == 16 {
                    ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)
                } else {
                    ((r >> 3) << 10) | ((g >> 3) << 5) | (b >> 3)
                };
                out.copy_from_slice(&value.to_le_bytes());
            }
            24 => out.copy_from_slice(&pixel[..3]),
            32 => out.copy_from_slice(pixel),
            _ => unreachable!(),
        }
    }
}
