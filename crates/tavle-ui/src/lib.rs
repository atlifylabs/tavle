#![recursion_limit = "256"]

extern crate gpui_kit as gpui;

pub mod app;
pub mod backend;
pub mod rich_text;
mod setup;
pub mod theme;

pub use app::TavleApp;
#[doc(hidden)]
pub use app::TavleApp as AtlifyBoardApp;
pub use backend::{UiBackend, UiLaunchConfig};
pub use theme::{BoardPalette, apply_board_theme, load_system_fonts};

#[cfg(test)]
mod resource_tests {
    #[test]
    fn windows_icon_resource_is_valid_multi_resolution_ico_bound_to_id_1() {
        let rc = include_str!("../assets/tavle.rc");
        assert!(
            rc.lines()
                .any(|line| line.trim() == r#"1 ICON "tavle.ico""#),
            "tavle.rc must bind resource ID 1 to tavle.ico for gpui_platform_windows::load_icon()"
        );

        let ico = include_bytes!("../assets/tavle.ico");
        assert!(ico.len() > 22, "tavle.ico too small");
        // ICO header: reserved=0 (u16 LE), type=1 (u16 LE), count (u16 LE)
        assert_eq!(&ico[0..4], &[0, 0, 1, 0], "invalid ICO magic header");
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert!(
            count >= 5,
            "expected multi-resolution ICO, got {count} frames"
        );

        let mut sizes = Vec::new();
        for i in 0..count {
            let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
            let width = if entry[0] == 0 {
                256u32
            } else {
                entry[0] as u32
            };
            let height = if entry[1] == 0 {
                256u32
            } else {
                entry[1] as u32
            };
            assert_eq!(width, height, "ICO frame must be square");
            let byte_len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
            let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
            let frame = &ico[offset..offset + byte_len];
            if width == 256 {
                assert_eq!(
                    &frame[0..8],
                    b"\x89PNG\r\n\x1a\n",
                    "256x256 ICO frame must be valid PNG"
                );
            } else {
                let hdr_size = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                let bmp_w = i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                let bmp_h = i32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]);
                let bpp = u16::from_le_bytes([frame[14], frame[15]]);
                assert_eq!(
                    hdr_size, 40,
                    "ICO frame {width}x{height} must use 40-byte DIB header"
                );
                assert_eq!(bmp_w, width as i32);
                assert_eq!(bmp_h, (height * 2) as i32);
                assert_eq!(bpp, 32);
            }
            sizes.push(width);
        }

        for required in [16u32, 32, 48, 256] {
            assert!(
                sizes.contains(&required),
                "tavle.ico missing required Windows taskbar/DPI size {required}x{required} (found: {sizes:?})"
            );
        }
    }
}
