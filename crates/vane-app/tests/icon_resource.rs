//! Contract tests for the application icon embedded into the Windows executable.
//!
//! Exercises the pure-Rust `.res` writer that `build.rs` hands to `link.exe`, against the real
//! `assets/vane.ico`, so a malformed resource is caught on every host rather than only in the
//! Windows release build.

#[path = "../build/icon_res.rs"]
mod icon_res;

use icon_res::{GROUP_ICON_ID, IconResError, build_res};

const ICO: &[u8] = include_bytes!("../../../assets/vane.ico");
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const EXPECTED_EDGES: [usize; 5] = [16, 24, 32, 48, 256];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// One decoded resource: `(type, id, data)`.
type Resource<'a> = (u16, u16, &'a [u8]);

fn parse_res(res: &[u8]) -> Vec<Resource<'_>> {
    let mut resources = Vec::new();
    let mut at = 0;
    while at < res.len() {
        assert_eq!(at % 4, 0, "every resource starts on a DWORD boundary");
        let data_len = le32(res, at) as usize;
        let header_len = le32(res, at + 4) as usize;
        assert_eq!(
            header_len, 32,
            "ordinal type and name give a 32-byte header"
        );
        assert_eq!(le16(res, at + 8), 0xFFFF, "type is an ordinal");
        assert_eq!(le16(res, at + 12), 0xFFFF, "name is an ordinal");
        let data_start = at + header_len;
        resources.push((
            le16(res, at + 10),
            le16(res, at + 14),
            &res[data_start..data_start + data_len],
        ));
        at = (data_start + data_len).next_multiple_of(4);
    }
    resources
}

/// `(edge, payload)` pairs read straight from the `.ico` directory.
fn ico_images() -> Vec<(usize, &'static [u8])> {
    let count = usize::from(le16(ICO, 4));
    (0..count)
        .map(|index| {
            let entry = 6 + index * 16;
            let edge = match ICO[entry] {
                0 => 256,
                edge => usize::from(edge),
            };
            let size = le32(ICO, entry + 8) as usize;
            let offset = le32(ICO, entry + 12) as usize;
            (edge, &ICO[offset..offset + size])
        })
        .collect()
}

#[test]
fn vane_ico_carries_every_required_size_as_png() {
    let images = ico_images();
    let edges: Vec<usize> = images.iter().map(|(edge, _)| *edge).collect();
    assert_eq!(edges, EXPECTED_EDGES);
    for (edge, payload) in images {
        assert!(
            payload.starts_with(PNG_SIGNATURE),
            "{edge}px image must be PNG-compressed"
        );
        let width = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
        assert_eq!(
            width as usize, edge,
            "{edge}px PNG header disagrees with the directory"
        );
    }
}

#[test]
fn res_file_embeds_each_image_and_a_matching_group_directory() {
    let res = build_res(ICO).expect("vane.ico converts to a resource file");
    let resources = parse_res(&res);

    let (null_type, null_id, null_data) = resources[0];
    assert_eq!(
        (null_type, null_id, null_data.len()),
        (0, 0, 0),
        "leading null resource"
    );

    let images = ico_images();
    let icons: Vec<&Resource<'_>> = resources.iter().filter(|r| r.0 == RT_ICON).collect();
    assert_eq!(icons.len(), images.len());
    for (index, ((_, id, data), (edge, payload))) in icons.iter().zip(&images).enumerate() {
        assert_eq!(usize::from(*id), index + 1, "RT_ICON ids are sequential");
        assert_eq!(data, payload, "{edge}px image is embedded byte-for-byte");
    }

    let groups: Vec<&Resource<'_>> = resources.iter().filter(|r| r.0 == RT_GROUP_ICON).collect();
    assert_eq!(groups.len(), 1, "exactly one icon group");
    let (_, group_id, group) = groups[0];
    assert_eq!(*group_id, GROUP_ICON_ID);
    assert_eq!(
        (le16(group, 0), le16(group, 2)),
        (0, 1),
        "GRPICONDIR header"
    );
    assert_eq!(usize::from(le16(group, 4)), images.len());
    for (index, (edge, payload)) in images.iter().enumerate() {
        let entry = 6 + index * 14;
        let width = if group[entry] == 0 {
            256
        } else {
            usize::from(group[entry])
        };
        assert_eq!(width, *edge, "group entry {index} width");
        assert_eq!(le16(group, entry + 4), 1, "planes");
        assert_eq!(le16(group, entry + 6), 32, "bit depth");
        assert_eq!(
            le32(group, entry + 8) as usize,
            payload.len(),
            "bytes in resource"
        );
        assert_eq!(
            usize::from(le16(group, entry + 12)),
            index + 1,
            "points at RT_ICON id"
        );
    }
}

#[test]
fn group_icon_id_matches_the_ordinal_gpui_and_the_runtime_loader_request() {
    assert_eq!(
        GROUP_ICON_ID,
        vane_app::resident::app_icon::APP_ICON_RESOURCE_ID,
        "GPUI registers its window class icon from resource ordinal 1"
    );
    assert_eq!(GROUP_ICON_ID, 1);
}

#[test]
fn malformed_icons_are_rejected_instead_of_embedded() {
    assert_eq!(build_res(&[]), Err(IconResError::Truncated));
    assert_eq!(
        build_res(&[0, 0, 2, 0, 1, 0]),
        Err(IconResError::NotAnIcon),
        "cursor, not icon"
    );
    assert_eq!(
        build_res(&[0, 0, 1, 0, 0, 0]),
        Err(IconResError::NotAnIcon),
        "no images"
    );
    let truncated = &ICO[..ICO.len() - 1];
    assert_eq!(
        build_res(truncated),
        Err(IconResError::Truncated),
        "last image cut short"
    );
    assert!(
        IconResError::TooManyImages.to_string().contains("too many"),
        "errors explain themselves in the build log"
    );
}
