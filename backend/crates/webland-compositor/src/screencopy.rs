//! `wlr-screencopy`, which is how grim asks for the screen.
//!
//! The compositor never sees the screen. Windows are streamed one at a time and
//! the browser decides where each sits, and draws the wallpaper and the chrome
//! around them, so there is no scene here to render the way a compositor with
//! outputs of its own would. A capture is therefore a question for the browser:
//! the frame is advertised at the output's size here, and filled from the
//! picture the browser sends back ([`ClientMessage::Screenshot`]).
//!
//! [`ClientMessage::Screenshot`]: webland_protocol::ClientMessage::Screenshot

use std::time::{Duration, Instant};

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};
use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
};
use smithay::utils::{Clock, Monotonic};
use smithay::wayland::shm::{BufferData, with_buffer_contents_mut};
use webland_core::Rect;

use crate::Webland;

/// How long the browser has to answer. Past this nobody is watching, or the
/// one who was has gone, and grim is owed a `failed` rather than a hang.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Captures waiting on the browser.
#[derive(Debug, Default)]
pub struct Screencopy {
    pending: Vec<Pending>,
    /// Ask the browser for the screen on the next pass.
    pub ask: bool,
}

#[derive(Debug)]
struct Pending {
    frame: ZwlrScreencopyFrameV1,
    /// What was asked for, in the output's device pixels.
    region: Rect,
    /// The client's buffer and when it was handed over; `None` until `copy`.
    buffer: Option<(WlBuffer, Instant)>,
    damage: bool,
}

pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Webland, ZwlrScreencopyManagerV1, _>(3, ());
}

/// The part of the output a capture covers, in device pixels: the whole of it,
/// or the logical `region` asked for, clipped to it.
fn device_region(output: &Output, region: Option<(i32, i32, i32, i32)>) -> Option<Rect> {
    let mode = output.current_mode()?;
    let scale = output.current_scale().fractional_scale();
    #[allow(clippy::cast_possible_truncation)]
    let device = |logical: i32| (f64::from(logical) * scale).round() as i32;
    let (x, y, w, h) = region.map_or((0, 0, mode.size.w, mode.size.h), |(x, y, w, h)| {
        (device(x), device(y), device(w), device(h))
    });
    let (left, top) = (x.max(0), y.max(0));
    let (right, bottom) = ((x + w).min(mode.size.w), (y + h).min(mode.size.h));
    (right > left && bottom > top).then(|| Rect {
        x: left,
        y: top,
        width: (right - left).unsigned_abs(),
        height: (bottom - top).unsigned_abs(),
    })
}

impl Screencopy {
    /// Fill every capture holding a buffer from the browser's picture: RGBA,
    /// `width` by `height`. Anything the picture does not reach stays black.
    pub fn fulfill(&mut self, width: u32, height: u32, rgba: &[u8]) {
        if rgba.len() < width as usize * height as usize * 4 {
            tracing::warn!(width, height, "screenshot shorter than it says");
            return;
        }
        let (ready, waiting) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|pending| pending.buffer.is_some());
        self.pending = waiting;
        let time = Duration::from(Clock::<Monotonic>::new().now());
        for pending in ready {
            let Some((buffer, _)) = &pending.buffer else {
                continue;
            };
            if !write(buffer, pending.region, width, height, rgba) {
                pending.frame.failed();
                continue;
            }
            if pending.damage {
                pending
                    .frame
                    .damage(0, 0, pending.region.width, pending.region.height);
            }
            let secs = time.as_secs();
            #[allow(clippy::cast_possible_truncation)]
            pending
                .frame
                .ready((secs >> 32) as u32, secs as u32, time.subsec_nanos());
        }
    }

    /// Fail the captures the browser never answered.
    pub fn expire(&mut self) {
        self.pending.retain(|pending| {
            let stale = pending
                .buffer
                .as_ref()
                .is_some_and(|(_, asked)| asked.elapsed() > TIMEOUT);
            if stale {
                tracing::warn!("no browser answered a screen capture");
                pending.frame.failed();
            }
            !stale
        });
    }

    fn forget(&mut self, frame: &ZwlrScreencopyFrameV1) {
        self.pending
            .retain(|pending| pending.frame.id() != frame.id());
    }
}

/// Copy `region` of the picture into the client's shm buffer, as the
/// little-endian ARGB the frame advertised: BGRA in memory.
fn write(buffer: &WlBuffer, region: Rect, width: u32, height: u32, rgba: &[u8]) -> bool {
    with_buffer_contents_mut(buffer, |ptr, len, data| {
        #[allow(clippy::cast_sign_loss)]
        let (offset, stride) = (data.offset.max(0) as usize, data.stride.max(0) as usize);
        // Checked again here, not only at `copy`: the pool is the client's, and
        // it may have been shrunk since.
        if !fits(len, &data, region) {
            return false;
        }
        // SAFETY: smithay hands us `len` bytes of the client's pool, mapped for
        // the length of this callback, and `fits` keeps every row inside them.
        #[allow(unsafe_code)]
        let pool = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        for row in 0..region.height as usize {
            let dst = &mut pool[offset + row * stride..][..region.width as usize * 4];
            dst.fill(0);
            #[allow(clippy::cast_sign_loss)]
            let y = region.y as usize + row;
            if y >= height as usize {
                continue;
            }
            #[allow(clippy::cast_sign_loss)]
            let x = (region.x as usize).min(width as usize);
            let columns = (region.width as usize).min(width as usize - x);
            let src = &rgba[(y * width as usize + x) * 4..][..columns * 4];
            for (d, &[r, g, b, a]) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                *d = [b, g, r, a];
            }
        }
        true
    })
    .unwrap_or(false)
}

/// Whether a client's buffer, `len` bytes of pool described by `data`, is the
/// one the frame asked for.
fn fits(len: usize, data: &BufferData, region: Rect) -> bool {
    let row = region.width as usize * 4;
    data.format == wl_shm::Format::Argb8888
        && data.width.unsigned_abs() == region.width
        && data.height.unsigned_abs() == region.height
        && data.offset >= 0
        && data.stride.unsigned_abs() as usize >= row
        && (data.offset.unsigned_abs() as usize)
            .checked_add(data.stride.unsigned_abs() as usize * region.height as usize)
            .is_some_and(|end| end <= len)
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for Webland {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        (): &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for Webland {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let (frame, region) = match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput { frame, .. } => (frame, None),
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                x,
                y,
                width,
                height,
                ..
            } => (frame, Some((x, y, width, height))),
            _ => return,
        };
        let frame = data_init.init(frame, ());
        // One output, so whichever the client named is this one.
        let Some(region) = device_region(&state.output, region) else {
            frame.failed();
            return;
        };
        frame.buffer(
            wl_shm::Format::Argb8888,
            region.width,
            region.height,
            region.width * 4,
        );
        if frame.version() >= 3 {
            frame.buffer_done();
        }
        state.screencopy.pending.push(Pending {
            frame,
            region,
            buffer: None,
            damage: false,
        });
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for Webland {
    fn request(
        state: &mut Self,
        _: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let (buffer, damage) = match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => (buffer, false),
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => (buffer, true),
            _ => {
                state.screencopy.forget(frame);
                return;
            }
        };
        let Some(pending) = state
            .screencopy
            .pending
            .iter_mut()
            .find(|pending| pending.frame.id() == frame.id())
        else {
            return;
        };
        if pending.buffer.is_some() {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                "frame already copied",
            );
            return;
        }
        if !with_buffer_contents_mut(&buffer, |_, len, data| fits(len, &data, pending.region))
            .unwrap_or(false)
        {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::InvalidBuffer,
                "not the buffer this frame asked for",
            );
            state.screencopy.forget(frame);
            return;
        }
        frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
        pending.buffer = Some((buffer, Instant::now()));
        pending.damage = damage;
        state.screencopy.ask = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, frame: &ZwlrScreencopyFrameV1, (): &()) {
        state.screencopy.forget(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(width: i32, height: i32, scale: f64) -> Output {
        let output = Output::new(
            String::from("test"),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        output.change_current_state(
            Some(smithay::output::Mode {
                size: (width, height).into(),
                refresh: 60_000,
            }),
            None,
            Some(smithay::output::Scale::Fractional(scale)),
            None,
        );
        output
    }

    #[test]
    fn regions_are_device_pixels_clipped_to_the_output() {
        let output = output(2000, 1000, 2.0);
        assert_eq!(
            device_region(&output, None),
            Some(Rect {
                x: 0,
                y: 0,
                width: 2000,
                height: 1000
            })
        );
        assert_eq!(
            device_region(&output, Some((-10, 100, 60, 1000))),
            Some(Rect {
                x: 0,
                y: 200,
                width: 100,
                height: 800
            })
        );
        assert_eq!(device_region(&output, Some((2000, 0, 10, 10))), None);
    }
}
