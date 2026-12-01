// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The desktop verbs on vsock CONTROL: `screenshot`, `key`, `pointer`
//! and `scroll`. The grammar is `vmm_virtio::vsock::control`'s.

use std::sync::Arc;

use vmm_devices::display::{DisplaySource, Rect};
use vmm_devices::input::{scale_to_tablet, PointerSink};
use vmm_virtio::gpu::GpuDisplay;
use vmm_virtio::input::VirtioInput;
use vmm_virtio::vsock::control::{
    ControlReply, DesktopRequest, RESPONSE_BODY_MAX,
};
use vmm_virtio::VirtioPciDevice;

/// Why a desktop verb answers `ERR` on a VM started without one.
pub(crate) const NO_DESKTOP: &str =
    "this VM has no desktop; start firehyve with --display WxH";

/// The largest picture `screenshot` encodes. The guest picks the
/// scanout size, up to what the GPU budget holds; past this the answer
/// is a refusal, not seconds of encoding on the control thread.
const SHOT_PIXELS_MAX: u64 = 3840 * 2160;

/// The desktop's devices, as the control verbs drive them.
pub(crate) struct Desktop {
    display: Arc<GpuDisplay>,
    keyboard: Arc<VirtioPciDevice<VirtioInput>>,
    tablet: Arc<VirtioPciDevice<VirtioInput>>,
}

impl Desktop {
    pub(super) fn new(
        display: Arc<GpuDisplay>,
        keyboard: Arc<VirtioPciDevice<VirtioInput>>,
        tablet: Arc<VirtioPciDevice<VirtioInput>>,
    ) -> Self {
        Self {
            display,
            keyboard,
            tablet,
        }
    }

    pub(crate) fn handle(&self, request: DesktopRequest) -> ControlReply {
        match request {
            DesktopRequest::Screenshot => match screenshot(&*self.display) {
                Ok(shot) => ControlReply::with_body(
                    [
                        "png".to_string(),
                        shot.width.to_string(),
                        shot.height.to_string(),
                    ],
                    shot.png,
                ),
                Err(why) => ControlReply::refused(why),
            },
            DesktopRequest::Key { code, down } => {
                match self.keyboard.device().key(code, down) {
                    Ok(()) => ControlReply::record([
                        "key".to_string(),
                        code.to_string(),
                        if down { "down" } else { "up" }.to_string(),
                    ]),
                    Err(why) => ControlReply::refused(why),
                }
            }
            DesktopRequest::Pointer { x, y, buttons } => {
                let (width, height) = self.display.size();
                if x >= width || y >= height {
                    return ControlReply::refused(format!(
                        "({x}, {y}) is outside the {width}x{height} display"
                    ));
                }
                // Both are below a size the GPU budget holds, which is
                // far below u16::MAX on either side.
                let extent = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
                self.tablet.pointer_event(
                    buttons,
                    scale_to_tablet(extent(x), extent(width)),
                    scale_to_tablet(extent(y), extent(height)),
                );
                ControlReply::record([
                    "pointer".to_string(),
                    x.to_string(),
                    y.to_string(),
                    buttons.to_string(),
                ])
            }
            DesktopRequest::Scroll(steps) => {
                match self.tablet.device().scroll(steps) {
                    Ok(()) => ControlReply::record([
                        "scroll".to_string(),
                        steps.to_string(),
                    ]),
                    Err(why) => ControlReply::refused(why),
                }
            }
        }
    }
}

struct Shot {
    width: u32,
    height: u32,
    png: Vec<u8>,
}

/// The display as a PNG, RGB, no alpha.
fn screenshot(display: &dyn DisplaySource) -> Result<Shot, String> {
    let (width, height) = display.size();
    if width == 0 || height == 0 {
        return Err("the guest shows no picture yet".to_string());
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > SHOT_PIXELS_MAX {
        return Err(format!(
            "a {width}x{height} display is larger than a screenshot takes"
        ));
    }
    let mut bgrx = vec![0u8; pixels as usize * 4];
    // The guest can change the mode between the two calls; then the
    // read is refused and the caller asks again.
    display
        .read_rect(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            &mut bgrx,
        )
        .map_err(|e| format!("the display changed under the read: {e}"))?;
    let rgb: Vec<u8> = bgrx
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    let png = encode_png(width, height, &rgb)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    if png.len() > RESPONSE_BODY_MAX {
        return Err(format!(
            "the PNG is {} bytes, more than {RESPONSE_BODY_MAX}",
            png.len()
        ));
    }
    Ok(Shot { width, height, png })
}

fn encode_png(
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgb)?;
    writer.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;

    /// A display of one colour, whose size can change between calls.
    struct Solid {
        sizes: Mutex<Vec<(u32, u32)>>,
    }

    impl Solid {
        fn new(sizes: &[(u32, u32)]) -> Self {
            Self {
                sizes: Mutex::new(sizes.to_vec()),
            }
        }
        fn now(&self) -> (u32, u32) {
            let mut sizes = self.sizes.lock().unwrap();
            if sizes.len() > 1 {
                sizes.remove(0)
            } else {
                sizes[0]
            }
        }
    }

    impl DisplaySource for Solid {
        fn size(&self) -> (u32, u32) {
            self.now()
        }
        fn take_damage(&self) -> Option<Rect> {
            None
        }
        fn read_rect(&self, r: Rect, dst: &mut [u8]) -> io::Result<()> {
            let (w, h) = self.now();
            if r.x + r.width > w || r.y + r.height > h {
                return Err(io::Error::other("outside"));
            }
            for px in dst.as_chunks_mut::<4>().0 {
                *px = [0x10, 0x20, 0x30, 0];
            }
            Ok(())
        }
    }

    #[test]
    fn a_screenshot_is_a_png_of_the_display() {
        let shot = screenshot(&Solid::new(&[(8, 4)])).expect("a picture");
        assert_eq!((shot.width, shot.height), (8, 4));
        let decoder = png::Decoder::new(io::Cursor::new(shot.png));
        let mut reader = decoder.read_info().expect("a PNG");
        let mut buf = vec![0; reader.output_buffer_size().expect("size")];
        let info = reader.next_frame(&mut buf).expect("a frame");
        assert_eq!((info.width, info.height), (8, 4));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        // B, G, R in, R, G, B out.
        assert_eq!(&buf[..3], [0x30, 0x20, 0x10]);
    }

    #[test]
    fn a_screenshot_of_nothing_or_too_much_is_refused() {
        assert!(screenshot(&Solid::new(&[(0, 0)])).is_err());
        assert!(screenshot(&Solid::new(&[(3841, 2160)])).is_err());
        assert!(screenshot(&Solid::new(&[(8192, 8192)])).is_err());
    }

    #[test]
    fn a_mode_change_during_the_read_is_refused_not_misread() {
        let err = screenshot(&Solid::new(&[(64, 64), (32, 32)]))
            .err()
            .expect("the size changed");
        assert!(err.contains("changed"), "{err}");
    }
}
