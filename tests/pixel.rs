#[path = "../kernel/src/drivers/pixel.rs"]
mod pixel;

#[test]
fn packs_rgb_and_preserves_scanline_guards() {
    let src = [0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0];
    let cases: &[(u8, &[u8])] = &[
        (15, &[0, 124, 224, 3, 31, 0]),
        (16, &[0, 248, 224, 7, 31, 0]),
        (24, &[0, 0, 255, 0, 255, 0, 255, 0, 0]),
        (32, &src),
    ];
    for &(bpp, expected) in cases {
        let mut screen = [0xA5; 64];
        // Nonzero x/y, padded stride, and unaligned destination.
        let start = 19;
        pixel::copy_bgrx_row(&src, &mut screen[start..start + expected.len()], bpp);
        assert_eq!(&screen[start..start + expected.len()], expected);
        assert!(screen[..start].iter().all(|&v| v == 0xA5));
        assert!(screen[start + expected.len()..].iter().all(|&v| v == 0xA5));
    }
}

#[test]
fn conversion_is_bounded_by_both_buffers() {
    let mut dst = [0xA5; 8];
    pixel::copy_bgrx_row(&[255; 9], &mut dst, 24);
    assert_eq!(dst, [255, 255, 255, 255, 255, 255, 0xA5, 0xA5]);
    pixel::copy_bgrx_row(&[0; 16], &mut dst[..4], 24);
    assert_eq!(dst, [0, 0, 0, 255, 255, 255, 0xA5, 0xA5]);
}
