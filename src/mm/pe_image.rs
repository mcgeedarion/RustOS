//! Bounded PE32+ header parsing for the loaded UEFI image's reservation.

pub(crate) fn image_size(headers: &[u8]) -> Option<usize> {
    let read16 = |offset: usize| -> Option<u16> {
        Some(u16::from_le_bytes(
            headers
                .get(offset..offset.checked_add(2)?)?
                .try_into()
                .ok()?,
        ))
    };
    let read32 = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            headers
                .get(offset..offset.checked_add(4)?)?
                .try_into()
                .ok()?,
        ))
    };
    if read16(0)? != 0x5a4d {
        return None;
    }
    let nt = read32(0x3c)? as usize;
    if read32(nt)? != 0x0000_4550 {
        return None;
    }
    let optional_len = read16(nt.checked_add(20)?)? as usize;
    if optional_len < 64 {
        return None;
    }
    let optional = nt.checked_add(24)?;
    if read16(optional)? != 0x020b {
        return None;
    }
    headers.get(optional..optional.checked_add(optional_len)?)?;
    let alignment = read32(optional + 32)? as usize;
    let image = read32(optional + 56)? as usize;
    let header_size = read32(optional + 60)? as usize;
    if alignment < 4096
        || !alignment.is_power_of_two()
        || image == 0
        || image % alignment != 0
        || header_size < optional + optional_len
        || header_size > image
    {
        return None;
    }
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header() -> [u8; 4096] {
        let mut bytes = [0u8; 4096];
        bytes[..2].copy_from_slice(&0x5a4du16.to_le_bytes());
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(&0x4550u32.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes[0xb8..0xbc].copy_from_slice(&4096u32.to_le_bytes());
        bytes[0xd0..0xd4].copy_from_slice(&0x25000u32.to_le_bytes());
        bytes[0xd4..0xd8].copy_from_slice(&1024u32.to_le_bytes());
        bytes
    }
    #[test]
    fn loaded_image_size_includes_virtual_zero_fill() {
        assert_eq!(image_size(&header()), Some(0x25000));
    }
    #[test]
    fn rejects_truncated_and_out_of_bounds_headers() {
        let mut bytes = header();
        assert_eq!(image_size(&bytes[..0x80]), None);
        assert_eq!(image_size(&bytes[..0x100]), None);
        bytes[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(image_size(&bytes), None);
    }
    #[test]
    fn rejects_wrong_format_and_impossible_image_spans() {
        let mut bytes = header();
        bytes[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
        assert_eq!(image_size(&bytes), None);
        bytes = header();
        bytes[0xd0..0xd4].fill(0);
        assert_eq!(image_size(&bytes), None);
        bytes = header();
        bytes[0xd4..0xd8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(image_size(&bytes), None);
        bytes = header();
        bytes[0xb8..0xbc].copy_from_slice(&4097u32.to_le_bytes());
        assert_eq!(image_size(&bytes), None);
    }
}
