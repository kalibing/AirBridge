//! Presentation skips stale decoded images, never compressed reference pictures.
use crate::media::{Model, Picture, lock};
use ffmpeg_next as ff;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

#[derive(Default)]
struct Pending {
    frame: Option<ff::frame::Video>,
    closed: bool,
    epoch: u64,
    decoded: u64,
    skipped: u64,
    /// The video window changed size; present the last picture again.
    redraw: bool,
}
struct Mailbox {
    state: Mutex<Pending>,
    ready: Condvar,
}
/// The mailbox of the newest display, for redraw requests from the UI thread.
static CURRENT: Mutex<std::sync::Weak<Mailbox>> = Mutex::new(std::sync::Weak::new());
/// Ask the active display worker to present its last GPU picture again.
pub fn request_redraw() {
    if let Some(mailbox) = lock(&CURRENT).upgrade() {
        lock(&mailbox.state).redraw = true;
        mailbox.ready.notify_one();
    }
}
pub struct Display {
    mailbox: Arc<Mailbox>,
    worker: Mutex<Option<JoinHandle<()>>>,
}
impl Display {
    pub fn new(model: Arc<Mutex<Model>>, generation: u64) -> Self {
        let mailbox = Arc::new(Mailbox {
            state: Mutex::new(Pending::default()),
            ready: Condvar::new(),
        });
        *lock(&CURRENT) = Arc::downgrade(&mailbox);
        let input = mailbox.clone();
        let worker = std::thread::spawn(move || {
            // Created on the first GPU frame; `gpu_failed` keeps the CPU path for
            // the rest of the session after any GPU error.
            let mut presenter: Option<crate::gpu_video::Presenter> = None;
            let mut gpu_failed = false;
            let _hide = HideVideoWindow(model.clone(), generation);
            let mut scaler: Option<ff::software::scaling::Context> = None;
            let mut last_smooth = None;
            let mut last_color = None;
            let mut displayed = 0u64;
            loop {
                let (mut decoded, epoch) = {
                    let mut slot = lock(&input.state);
                    while slot.frame.is_none() && !slot.closed && !slot.redraw {
                        slot = input.ready.wait(slot).unwrap_or_else(|p| p.into_inner());
                    }
                    if slot.closed {
                        return;
                    }
                    let redraw = std::mem::take(&mut slot.redraw);
                    match slot.frame.take() {
                        Some(frame) => (frame, slot.epoch),
                        None => {
                            drop(slot);
                            if redraw && let Some(p) = presenter.as_mut() {
                                if let Err(error) = p.redraw() {
                                    log::warn!("GPU redraw failed: {error}");
                                }
                            }
                            continue;
                        }
                    }
                };
                let arrived = decoded.pts();
                if !gpu_failed
                    && let Some(gpu) = crate::gpu_video::shared()
                    && gpu.owns(&decoded)
                {
                    match present_on_gpu(gpu, &mut presenter, &decoded, &model) {
                        Ok(()) => {
                            if record_display(&input, epoch, &model, generation, arrived, &mut displayed, None) {
                                return;
                            }
                            continue;
                        }
                        Err(error) => {
                            log::warn!("GPU presentation failed, using CPU conversion: {error}");
                            gpu_failed = true;
                            presenter = None;
                            hide_video_window(&model, generation);
                        }
                    }
                }
                let result = (|| -> Result<Picture, ff::Error> {
                    if decoded.format() == ff::format::Pixel::D3D11 {
                        let mut downloaded = ff::frame::Video::empty();
                        let result = unsafe {
                            ff::ffi::av_hwframe_transfer_data(
                                downloaded.as_mut_ptr(),
                                decoded.as_ptr(),
                                0,
                            )
                        };
                        if result < 0 {
                            return Err(ff::Error::from(result));
                        }
                        // av_hwframe_transfer_data copies pixels only. Without the
                        // colour metadata a full-range stream was read as limited
                        // range and stretched: blown-out, over-exposed highlights.
                        unsafe {
                            ff::ffi::av_frame_copy_props(downloaded.as_mut_ptr(), decoded.as_ptr());
                        }
                        decoded = downloaded;
                    }
                    let recorder = lock(&model).recorder.clone();
                    if let Some(recorder) = recorder {
                        recorder.video(&decoded);
                    }
                    let (width, height) = (decoded.width(), decoded.height());
                    let (bounds, smooth, unfiltered) = {
                        let m = lock(&model);
                        (m.display_size, m.smooth_scaling, m.unfiltered_scaling)
                    };
                    let (out_width, out_height) = presentation_size(width, height, bounds);
                    let color = color_details(&decoded);
                    if scaler.as_ref().is_none_or(|s| {
                        s.input().width != width
                            || s.input().height != height
                            || s.input().format != decoded.format()
                            || s.output().width != out_width
                            || s.output().height != out_height
                            || last_smooth != Some((smooth, unfiltered))
                            || last_color != Some(color)
                    }) {
                        scaler = Some(ff::software::scaling::Context::get(
                            decoded.format(),
                            width,
                            height,
                            ff::format::Pixel::BGRA,
                            out_width,
                            out_height,
                            // Both filters suppress downscale aliasing. Bicubic keeps
                            // text crisp without Lanczos' ringing halos, which made the
                            // picture look over-sharpened next to the device itself;
                            // area averaging is available for a softer picture.
                            // ACCURATE_RND is omitted: it disables swscale's SIMD paths
                            // and the difference is invisible after BGRA conversion.
                            if unfiltered {
                                ff::software::scaling::Flags::POINT
                            } else if smooth {
                                ff::software::scaling::Flags::AREA
                            } else {
                                ff::software::scaling::Flags::BICUBIC
                            },
                        )?);
                        // swscale assumes BT.601 limited range for NV12/YUV420P unless
                        // told otherwise. iOS streams are BT.709 and may be full range;
                        // the wrong range stretched levels and blew out highlights.
                        unsafe {
                            let (space, full) = color;
                            ff::ffi::sws_setColorspaceDetails(
                                scaler.as_mut().unwrap().as_mut_ptr(),
                                ff::ffi::sws_getCoefficients(space),
                                i32::from(full),
                                ff::ffi::sws_getCoefficients(ff::ffi::SWS_CS_DEFAULT as i32),
                                1,
                                0,
                                1 << 16,
                                1 << 16,
                            );
                        }
                        last_smooth = Some((smooth, unfiltered));
                        last_color = Some(color);
                        log::info!(
                            "display video format {width}x{height} -> {out_width}x{out_height} colour={color:?} scaling={}",
                            if unfiltered {
                                "unfiltered-nearest"
                            } else if smooth {
                                "smooth"
                            } else {
                                "sharp"
                            }
                        );
                    }
                    let mut bgra = ff::frame::Video::empty();
                    scaler.as_mut().unwrap().run(&decoded, &mut bgra)?;
                    let row = out_width as usize * 4;
                    let stride = bgra.stride(0);
                    let mut pixels = Vec::with_capacity(row * out_height as usize);
                    if stride == row {
                        pixels.extend_from_slice(&bgra.data(0)[..row * out_height as usize]);
                    } else {
                        for line in bgra
                            .data(0)
                            .chunks(stride)
                            .take(out_height as usize)
                        {
                            pixels.extend_from_slice(&line[..row]);
                        }
                    }
                    Ok(Picture {
                        width: out_width,
                        height: out_height,
                        pixels,
                    })
                })();
                match result {
                    Ok(picture) => {
                        if record_display(&input, epoch, &model, generation, arrived, &mut displayed, Some(picture)) {
                            return;
                        }
                    }
                    Err(e) => log::warn!("display conversion failed: {e}"),
                }
            }
        });
        Self {
            mailbox,
            worker: Mutex::new(Some(worker)),
        }
    }
    pub fn push(&self, frame: ff::frame::Video) {
        let mut slot = lock(&self.mailbox.state);
        if slot.closed {
            return;
        }
        slot.decoded += 1;
        if slot.frame.replace(frame).is_some() {
            slot.skipped += 1;
        }
        self.mailbox.ready.notify_one();
    }
    pub fn flush(&self) {
        let mut slot = lock(&self.mailbox.state);
        slot.frame = None;
        slot.epoch += 1;
    }
    pub fn close(&self) {
        {
            let mut slot = lock(&self.mailbox.state);
            slot.closed = true;
            slot.frame = None;
            self.mailbox.ready.notify_all();
        }
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
    }
}

/// Account for a displayed picture. `picture` is the CPU image to paint, or
/// `None` when the GPU already presented it. Returns true when the session ended.
fn record_display(
    input: &Mailbox,
    epoch: u64,
    model: &Arc<Mutex<Model>>,
    generation: u64,
    arrived: Option<i64>,
    displayed: &mut u64,
    picture: Option<Picture>,
) -> bool {
    let slot = lock(&input.state);
    if slot.closed || slot.epoch != epoch {
        return false;
    }
    let mut m = lock(model);
    if m.generation != generation {
        return true;
    }
    *displayed += 1;
    m.frames += 1;
    if let Some(arrived) = arrived {
        let ms = (crate::media::clock_us() - arrived) as f32 / 1000.0;
        if (0.0..10_000.0).contains(&ms) {
            m.latency_ms = if m.latency_ms == 0.0 {
                ms
            } else {
                m.latency_ms * 0.9 + ms * 0.1
            };
        }
    }
    let gpu = picture.is_none();
    match picture {
        Some(picture) => {
            m.picture = Some(Arc::new(picture));
            m.gpu_video = false;
        }
        None => m.gpu_video = true,
    }
    drop(m);
    if gpu {
        // The UI thread only needs to repaint when the GPU path starts, to show
        // the video window and stop painting the CPU picture underneath.
        crate::ui::show_video_window(true);
    } else {
        crate::ui::notify_video_frame();
    }
    if *displayed == 1 || displayed.is_multiple_of(120) {
        log::info!(
            "video progress generation={generation} decoded={} displayed={displayed} skipped_display={} gpu={gpu}",
            slot.decoded,
            slot.skipped
        );
    }
    false
}

/// Present a D3D11 frame through the GPU, downloading it only while recording.
fn present_on_gpu(
    gpu: &'static crate::gpu_video::Gpu,
    presenter: &mut Option<crate::gpu_video::Presenter>,
    decoded: &ff::frame::Video,
    model: &Arc<Mutex<Model>>,
) -> Result<(), String> {
    if presenter.is_none() {
        let hwnd = crate::ui::video_window().ok_or("video window missing")?;
        *presenter = Some(crate::gpu_video::Presenter::new(gpu, hwnd, model.clone())?);
    }
    let recorder = lock(model).recorder.clone();
    if let Some(recorder) = recorder.filter(|r| r.active()) {
        let mut downloaded = ff::frame::Video::empty();
        let result = unsafe {
            ff::ffi::av_hwframe_transfer_data(downloaded.as_mut_ptr(), decoded.as_ptr(), 0)
        };
        if result >= 0 {
            unsafe {
                ff::ffi::av_frame_copy_props(downloaded.as_mut_ptr(), decoded.as_ptr());
            }
            recorder.video(&downloaded);
        }
    }
    let options = {
        let m = lock(model);
        crate::gpu_video::Options {
            color: color_details(decoded),
            rotation: m.rotation,
            smooth: m.smooth_scaling,
            unfiltered: m.unfiltered_scaling,
            stats: m.show_stats,
        }
    };
    presenter.as_mut().unwrap().render(decoded, options)
}

/// Hide the GPU video window when this display's session no longer shows video.
fn hide_video_window(model: &Arc<Mutex<Model>>, generation: u64) {
    let mut m = lock(model);
    if m.generation == generation && m.gpu_video {
        m.gpu_video = false;
        drop(m);
        crate::ui::show_video_window(false);
    }
}
struct HideVideoWindow(Arc<Mutex<Model>>, u64);
impl Drop for HideVideoWindow {
    fn drop(&mut self) {
        hide_video_window(&self.0, self.1);
    }
}

/// The swscale coefficient set and full-range flag the frame declares.
fn color_details(frame: &ff::frame::Video) -> (i32, bool) {
    use ff::ffi::{AVColorRange, AVColorSpace};
    let (space, range, height) = unsafe {
        let raw = &*frame.as_ptr();
        (raw.colorspace, raw.color_range, raw.height)
    };
    let full = range == AVColorRange::AVCOL_RANGE_JPEG
        || matches!(
            frame.format(),
            ff::format::Pixel::YUVJ420P | ff::format::Pixel::YUVJ422P | ff::format::Pixel::YUVJ444P
        );
    let coefficients = match space {
        AVColorSpace::AVCOL_SPC_BT709 => ff::ffi::SWS_CS_ITU709,
        AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL => {
            ff::ffi::SWS_CS_BT2020
        }
        AVColorSpace::AVCOL_SPC_UNSPECIFIED if height >= 720 => ff::ffi::SWS_CS_ITU709,
        _ => ff::ffi::SWS_CS_ITU601,
    };
    (coefficients as i32, full)
}

fn presentation_size(width: u32, height: u32, bounds: (u32, u32)) -> (u32, u32) {
    if bounds.0 == 0 || bounds.1 == 0 {
        return (width, height);
    }
    let scale = (bounds.0 as f64 / width as f64)
        .min(bounds.1 as f64 / height as f64)
        .min(1.0);
    (
        (width as f64 * scale).round().max(1.0) as u32,
        (height as f64 * scale).round().max(1.0) as u32,
    )
}

impl Drop for Display {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaling_choice_updates_live_without_changing_stream_dimensions() {
        ff::init().unwrap();
        let model = Arc::new(Mutex::new(Model {
            generation: 1,
            display_size: (43, 57),
            ..Default::default()
        }));
        let display = Display::new(model.clone(), 1);
        let mut images = Vec::new();
        for (smooth, unfiltered) in [(false, false), (true, false), (false, false), (false, true)] {
            {
                let mut m = lock(&model);
                m.smooth_scaling = smooth;
                m.unfiltered_scaling = unfiltered;
                m.picture = None;
            }
            let mut frame = ff::frame::Video::new(ff::format::Pixel::YUV420P, 96, 128);
            let stride = frame.stride(0);
            for row in frame.data_mut(0).chunks_mut(stride).take(128) {
                for (x, value) in row.iter_mut().take(96).enumerate() {
                    *value = if (x / 3) % 2 == 0 { 16 } else { 235 };
                }
            }
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            display.push(frame);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while lock(&model).picture.is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            images.push(lock(&model).picture.clone().unwrap());
        }
        assert_ne!(
            images[0].pixels, images[1].pixels,
            "live filter did not change"
        );
        assert_eq!(
            images[0].pixels, images[2].pixels,
            "sharp filter was not restored"
        );
        assert_eq!((images[0].width, images[0].height), (43, 57));
        assert_ne!(
            images[0].pixels, images[3].pixels,
            "unfiltered mode did not change sampling"
        );
        display.close();
    }
    #[test]
    fn phone_fine_details_downscale_without_pixel_aliasing() {
        ff::init().unwrap();
        let model = Arc::new(Mutex::new(Model {
            generation: 1,
            display_size: (434, 943),
            ..Default::default()
        }));
        let display = Display::new(model.clone(), 1);
        let mut frame = ff::frame::Video::new(ff::format::Pixel::YUV420P, 1884, 4096);
        let stride = frame.stride(0);
        for row in frame.data_mut(0).chunks_mut(stride).take(4096) {
            for (x, value) in row.iter_mut().take(1884).enumerate() {
                *value = if x % 2 == 0 { 16 } else { 235 };
            }
        }
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        display.push(frame);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while lock(&model).picture.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let picture = lock(&model).picture.clone().unwrap();
        let row = &picture.pixels[(picture.height / 2 * picture.width * 4) as usize..];
        let values: Vec<_> = row
            .as_chunks::<4>()
            .0
            .iter()
            .take(picture.width as usize - 10)
            .skip(10)
            .map(|p| p[0])
            .collect();
        let spread = *values.iter().max().unwrap() as i32 - *values.iter().min().unwrap() as i32;
        assert!(
            spread < 64,
            "fine details aliased into visible blocks: brightness spread {spread}"
        );
        display.close();
    }
    #[test]
    fn conversion_matches_window_and_never_upscales() {
        assert_eq!(presentation_size(1884, 4096, (500, 1000)), (460, 1000));
        assert_eq!(presentation_size(1884, 4096, (3840, 2160)), (994, 2160));
        assert_eq!(presentation_size(64, 96, (500, 1000)), (64, 96));
        assert_eq!(presentation_size(1884, 4096, (0, 0)), (1884, 4096));
    }
    #[test]
    fn large_video_conversion_tracks_window_resize() {
        ff::init().unwrap();
        let model = Arc::new(Mutex::new(Model {
            generation: 1,
            display_size: (500, 1000),
            ..Default::default()
        }));
        let display = Display::new(model.clone(), 1);
        for (size, expected) in [((500, 1000), (460, 1000)), ((3840, 2160), (994, 2160))] {
            {
                let mut m = lock(&model);
                m.display_size = size;
                m.picture = None;
            }
            let mut frame = ff::frame::Video::new(ff::format::Pixel::YUV420P, 1884, 4096);
            for plane in 0..3 {
                frame.data_mut(plane).fill(128);
            }
            display.push(frame);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while lock(&model).picture.is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let picture = lock(&model).picture.clone().unwrap();
            assert_eq!((picture.width, picture.height), expected);
            assert_eq!(picture.pixels.len(), (expected.0 * expected.1 * 4) as usize);
        }
        display.close();
    }
}
