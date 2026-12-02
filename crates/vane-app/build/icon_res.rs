//! Pure-Rust Windows `.res` writer for the application icon.
//!
//! Converts `assets/vane.ico` into a compiled resource (`RT_ICON` images plus one
//! `RT_GROUP_ICON` directory) that MSVC `link.exe` accepts directly. No `rc.exe`, `windres` or
//! extra crate is needed, so the same build script runs on Windows CI and on the Linux-hosted
//! cross-clippy check. Shared by `build.rs` and the integration tests via `#[path]`.

use std::fmt;

/// Resource id of the application icon group; GPUI and `LoadImageW` look up ordinal `1`.
pub const GROUP_ICON_ID: u16 = 1;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANG_EN_US: u16 = 0x0409;
/// `MOVEABLE | DISCARDABLE`, what `rc.exe` emits for `RT_ICON`.
const FLAGS_ICON: u16 = 0x1010;
/// `MOVEABLE | PURE | DISCARDABLE`, what `rc.exe` emits for `RT_GROUP_ICON`.
const FLAGS_GROUP: u16 = 0x1030;
const RESOURCE_HEADER_LEN: u32 = 32;
const ICO_HEADER_LEN: usize = 6;
const ICO_ENTRY_LEN: usize = 16;

/// Why an `.ico` could not be turned into a resource file.
#[derive(Debug, PartialEq, Eq)]
pub enum IconResError {
    /// The file ends before its directory or an image it declares.
    Truncated,
    /// The directory is not an icon (`reserved == 0`, `type == 1`, at least one image).
    NotAnIcon,
    /// The directory lists more images than a resource group can number.
    TooManyImages,
}

impl fmt::Display for IconResError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("icon file is truncated"),
            Self::NotAnIcon => f.write_str("icon file has no valid ICONDIR header"),
            Self::TooManyImages => f.write_str("icon file lists too many images"),
        }
    }
}

impl std::error::Error for IconResError {}

/// One image entry of an `.ico` directory plus its payload.
struct IconImage<'a> {
    width: u8,
    height: u8,
    colors: u8,
    planes: u16,
    bit_count: u16,
    data: &'a [u8],
}

fn le_u16(bytes: &[u8], at: usize) -> Result<u16, IconResError> {
    let raw = bytes.get(at..at + 2).ok_or(IconResError::Truncated)?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn le_u32(bytes: &[u8], at: usize) -> Result<u32, IconResError> {
    let raw = bytes.get(at..at + 4).ok_or(IconResError::Truncated)?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn parse_ico(ico: &[u8]) -> Result<Vec<IconImage<'_>>, IconResError> {
    if le_u16(ico, 0)? != 0 || le_u16(ico, 2)? != 1 {
        return Err(IconResError::NotAnIcon);
    }
    let count = usize::from(le_u16(ico, 4)?);
    if count == 0 {
        return Err(IconResError::NotAnIcon);
    }
    let mut images = Vec::with_capacity(count);
    for index in 0..count {
        let entry = ICO_HEADER_LEN + index * ICO_ENTRY_LEN;
        let header = ico
            .get(entry..entry + ICO_ENTRY_LEN)
            .ok_or(IconResError::Truncated)?;
        let size = le_u32(ico, entry + 8)? as usize;
        let offset = le_u32(ico, entry + 12)? as usize;
        let end = offset.checked_add(size).ok_or(IconResError::Truncated)?;
        images.push(IconImage {
            width: header[0],
            height: header[1],
            colors: header[2],
            planes: le_u16(ico, entry + 4)?,
            bit_count: le_u16(ico, entry + 6)?,
            data: ico.get(offset..end).ok_or(IconResError::Truncated)?,
        });
    }
    Ok(images)
}

/// Append one resource: a 32-byte header with ordinal type and name, then the data, DWORD-padded.
fn push_resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    let data_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&RESOURCE_HEADER_LEN.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&language.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // Version
    out.extend_from_slice(&0_u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Build a complete `.res` file embedding every image of `ico` as the main application icon.
///
/// # Errors
///
/// Returns [`IconResError`] when `ico` is not a well-formed icon directory.
pub fn build_res(ico: &[u8]) -> Result<Vec<u8>, IconResError> {
    let images = parse_ico(ico)?;
    let count = u16::try_from(images.len()).map_err(|_| IconResError::TooManyImages)?;

    let mut group = Vec::with_capacity(ICO_HEADER_LEN + images.len() * 14);
    group.extend_from_slice(&0_u16.to_le_bytes());
    group.extend_from_slice(&1_u16.to_le_bytes());
    group.extend_from_slice(&count.to_le_bytes());

    // The leading null resource marks the file as 32-bit `.res`.
    let mut out = Vec::new();
    push_resource(&mut out, 0, 0, 0, 0, &[]);
    for (index, image) in images.iter().enumerate() {
        let id = u16::try_from(index + 1).map_err(|_| IconResError::TooManyImages)?;
        push_resource(&mut out, RT_ICON, id, FLAGS_ICON, LANG_EN_US, image.data);
        group.push(image.width);
        group.push(image.height);
        group.push(image.colors);
        group.push(0);
        group.extend_from_slice(&image.planes.to_le_bytes());
        group.extend_from_slice(&image.bit_count.to_le_bytes());
        let bytes = u32::try_from(image.data.len()).unwrap_or(u32::MAX);
        group.extend_from_slice(&bytes.to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_resource(
        &mut out,
        RT_GROUP_ICON,
        GROUP_ICON_ID,
        FLAGS_GROUP,
        LANG_EN_US,
        &group,
    );
    Ok(out)
}
