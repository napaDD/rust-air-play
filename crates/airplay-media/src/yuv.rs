//! Shared YUV plane packing and chroma dimension helpers.

/// Returns `(chroma_width, chroma_height)` for 4:2:0 pixel formats using ceiling division.
#[must_use]
pub(crate) fn chroma_dimensions(width: usize, height: usize) -> (usize, usize) {
    (width.div_ceil(2), height.div_ceil(2))
}

/// Copies `height` rows of `width` bytes from a strided `src` buffer into a tightly packed `Vec<u8>`.
pub(crate) fn pack_plane(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Option<Vec<u8>> {
    if stride < width {
        return None;
    }
    let total = width.checked_mul(height)?;
    if stride == width {
        return src.get(..total).map(<[u8]>::to_vec);
    }
    let mut dst = Vec::with_capacity(total);
    for row in 0..height {
        let start = row.checked_mul(stride)?;
        let end = start.checked_add(width)?;
        dst.extend_from_slice(src.get(start..end)?);
    }
    Some(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_plane_copies_tightly_when_stride_equals_width() {
        let src = [1u8, 2, 3, 4, 5, 6, 99, 100];
        let packed = pack_plane(&src, 3, 2, 3).expect("pack exact stride");
        assert_eq!(packed, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn pack_plane_strips_padding_when_stride_exceeds_width() {
        let src = [1u8, 2, 255, 3, 4, 255];
        let packed = pack_plane(&src, 2, 2, 3).expect("pack padded stride");
        assert_eq!(packed, vec![1, 2, 3, 4]);
    }

    #[test]
    fn pack_plane_rejects_invalid_stride_or_short_buffer() {
        assert_eq!(pack_plane(&[1, 2, 3], 3, 1, 2), None);
        assert_eq!(pack_plane(&[1, 2, 3], 3, 2, 3), None);
    }
}
