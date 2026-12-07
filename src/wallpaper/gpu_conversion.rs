//! Exact P010 conversion for desktop movies. Other formats stay in videoconvert.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;

use bytes::Bytes;
use gstreamer as gst;
use gstreamer_video::{self as video, prelude::*};
use iced::futures::executor::block_on;
use iced::wgpu::{self, util::DeviceExt};

pub(super) fn configure(
    source: &gst::Pad,
    sink: &gstreamer_app::AppSink,
    output_rate: gst::Fraction,
) {
    let sink = sink.clone();
    let select = move |caps: &gst::CapsRef| {
        let supported = video::VideoInfo::from_caps(caps).is_ok_and(|info| supports(&info));
        let selected = gst::Caps::builder("video/x-raw")
            .field("format", if supported { "P010_10LE" } else { "RGBA" })
            .field("framerate", output_rate)
            .build();
        sink.set_caps(Some(&selected));
    };
    if let Some(caps) = source.current_caps() {
        select(&caps);
    }
    // Do not freeze the decoder's initial dimensions or color metadata. A new
    // stream may resize or need the ordinary RGBA conversion instead.
    source.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, probe| {
        if let Some(gst::PadProbeData::Event(event)) = &probe.data {
            if let gst::EventView::Caps(event) = event.view() {
                select(event.caps());
            }
        }
        gst::PadProbeReturn::Ok
    });
}

pub(super) fn supports(info: &video::VideoInfo) -> bool {
    info.format() == video::VideoFormat::P01010le
        && info.width() >= 2
        && info.width().is_multiple_of(2)
        && info.height() >= 2
        && info.height().is_multiple_of(2)
        && info.width() <= 8192
        && info.height() <= 8192
        && info.interlace_mode() == video::VideoInterlaceMode::Progressive
        && info.views() == 1
        && matches!(
            info.multiview_mode(),
            video::VideoMultiviewMode::None | video::VideoMultiviewMode::Mono
        )
        && info.colorimetry().to_string() == "2:3:7:1"
        && info.chroma_site() == video::VideoChromaSite::MPEG2
}

#[cfg(feature = "amd-native")]
fn buffer_is_interlaced(buffer: &gst::BufferRef) -> bool {
    buffer
        .video_flags()
        .contains(video::VideoBufferFlags::INTERLACED)
        || buffer.meta::<video::VideoMeta>().is_some_and(|meta| {
            meta.video_frame_flags()
                .contains(video::VideoFrameFlags::INTERLACED)
        })
}

/// Native frame unmapping can wait on the driver. Retire at most one queued
/// frame and one in-flight frame away from presentation; never grow a backlog.
#[derive(Debug)]
struct ReleasedFrame {
    _frame: video::VideoFrame<video::video_frame::Readable>,
    // Drop the mapping before releasing its shared VA ownership state.
    #[cfg(feature = "amd-native")]
    _native: Option<Arc<super::native::Frame>>,
}

#[cfg(all(test, feature = "amd-native"))]
type ReleaseGate = (
    std::sync::mpsc::SyncSender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[derive(Debug)]
pub(crate) struct FrameReleaser {
    sender: Option<std::sync::mpsc::SyncSender<ReleasedFrame>>,
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(all(test, feature = "amd-native"))]
    gate: Arc<std::sync::Mutex<Option<ReleaseGate>>>,
}

impl FrameReleaser {
    pub fn new() -> Option<Arc<Self>> {
        let (sender, frames) = std::sync::mpsc::sync_channel(1);
        #[cfg(all(test, feature = "amd-native"))]
        let gate = Arc::new(std::sync::Mutex::new(None::<ReleaseGate>));
        #[cfg(all(test, feature = "amd-native"))]
        let worker_gate = gate.clone();
        let worker = std::thread::Builder::new()
            .name("wallpaper-release".into())
            .spawn(move || {
                for frame in frames {
                    #[cfg(all(test, feature = "amd-native"))]
                    if let Some((entered, resume)) = worker_gate.lock().unwrap().take() {
                        let _ = entered.send(());
                        let _ = resume.recv();
                    }
                    drop(frame);
                }
            })
            .ok()?;
        Some(Arc::new(Self {
            sender: Some(sender),
            worker: Some(worker),
            #[cfg(all(test, feature = "amd-native"))]
            gate,
        }))
    }

    #[cfg(all(test, feature = "amd-native"))]
    pub(super) fn hold_next_release(
        &self,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered, waiting) = std::sync::mpsc::sync_channel(1);
        let (resume, release) = std::sync::mpsc::sync_channel(1);
        *self.gate.lock().unwrap() = Some((entered, release));
        (waiting, resume)
    }
}

impl Drop for FrameReleaser {
    fn drop(&mut self) {
        // Frames retain this owner, so close and drain only after the pipeline
        // and its final displayed frame have both relinquished it.
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Retaining the immutable input makes CPU recovery independent of GPU health.
/// Only fallback consumers and loop crossfades materialize RGBA, once per frame.
#[derive(Debug)]
pub(crate) struct P010Frame {
    pub info: video::VideoInfo,
    frame: Option<video::VideoFrame<video::video_frame::Readable>>,
    #[cfg(feature = "amd-native")]
    mapped: OnceLock<Result<video::VideoFrame<video::video_frame::Readable>, gst::FlowError>>,
    #[cfg(feature = "amd-native")]
    native: Option<Arc<super::native::Frame>>,
    rgba: OnceLock<Result<Bytes, gst::FlowError>>,
    releaser: Option<Arc<FrameReleaser>>,
}

impl P010Frame {
    pub fn new(
        frame: video::VideoFrame<video::video_frame::Readable>,
        releaser: Option<Arc<FrameReleaser>>,
    ) -> Self {
        Self {
            info: frame.info().clone(),
            frame: Some(frame),
            #[cfg(feature = "amd-native")]
            native: None,
            #[cfg(feature = "amd-native")]
            mapped: OnceLock::new(),
            rgba: OnceLock::new(),
            releaser,
        }
    }

    #[cfg(feature = "amd-native")]
    pub fn native(
        buffer: Arc<super::native::Frame>,
        mut info: video::VideoInfo,
        releaser: Option<Arc<FrameReleaser>>,
    ) -> Result<Self, gst::FlowError> {
        let mapped = OnceLock::new();
        if !buffer.ready() || !supports(&info) || buffer_is_interlaced(&buffer.buffer) {
            // Preserve source-side mapping and effective VideoMeta strides on
            // the ordinary path, including startup before GPU initialization.
            let _cpu = buffer.cpu();
            buffer.map()?;
            let frame = video::VideoFrame::from_buffer_readable(buffer.buffer.clone(), &info)
                .map_err(|_| gst::FlowError::Error)?;
            info = frame.info().clone();
            let _ = mapped.set(Ok(frame));
        }
        Ok(Self {
            info,
            frame: None,
            native: Some(buffer),
            mapped,
            rgba: OnceLock::new(),
            releaser,
        })
    }

    #[cfg(feature = "wallpaper-test")]
    pub fn pts(&self) -> Option<u64> {
        self.native
            .as_deref()
            .map(|frame| frame.buffer.as_ref())
            .or_else(|| self.frame.as_ref().map(|frame| frame.buffer()))
            .and_then(|buffer| buffer.pts())
            .map(|pts| pts.nseconds())
    }

    fn mapped(&self) -> Result<&video::VideoFrame<video::video_frame::Readable>, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        let _cpu = self.native.as_ref().map(|frame| frame.cpu());
        self.mapped_inner()
    }

    fn mapped_inner(
        &self,
    ) -> Result<&video::VideoFrame<video::video_frame::Readable>, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        if let Some(frame) = &self.native {
            frame.map()?;
            return self
                .mapped
                .get_or_init(|| {
                    video::VideoFrame::from_buffer_readable(frame.buffer.clone(), &self.info)
                        .map_err(|_| gst::FlowError::Error)
                })
                .as_ref()
                .map_err(|error| *error);
        }
        Ok(self.frame.as_ref().unwrap())
    }

    pub fn rgba(&self) -> Result<Bytes, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        let _cpu = self.native.as_ref().map(|frame| frame.cpu());
        self.rgba_inner()
    }

    pub fn try_rgba(&self) -> Result<Option<Bytes>, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        let _cpu = if let Some(frame) = &self.native {
            let Some(guard) = frame.try_cpu() else {
                return Ok(None);
            };
            Some(guard)
        } else {
            None
        };
        self.rgba_inner().map(Some)
    }

    fn rgba_inner(&self) -> Result<Bytes, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        if self.native.as_ref().is_some_and(|frame| !frame.valid()) {
            return Err(gst::FlowError::Error);
        }
        self.rgba
            .get_or_init(|| {
                let frame = self.mapped_inner()?.as_video_frame_ref();
                let info = frame.info();
                let output = video::VideoInfo::builder(
                    video::VideoFormat::Rgba,
                    info.width(),
                    info.height(),
                )
                .fps(info.fps())
                .colorimetry(&"sRGB".parse().unwrap())
                .build()
                .map_err(|_| gst::FlowError::NotNegotiated)?;
                let converter = video::VideoConverter::new(info, &output, None)
                    .map_err(|_| gst::FlowError::NotNegotiated)?;
                let mut buffer =
                    gst::Buffer::with_size(output.size()).map_err(|_| gst::FlowError::Error)?;
                {
                    let mut target = video::VideoFrameRef::from_buffer_ref_writable(
                        buffer.get_mut().unwrap(),
                        &output,
                    )
                    .map_err(|_| gst::FlowError::Error)?;
                    converter.frame_ref(&frame, &mut target);
                }
                let mapped = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                Ok(Bytes::copy_from_slice(mapped.as_slice()))
            })
            .clone()
    }
}

impl Drop for P010Frame {
    fn drop(&mut self) {
        if let Some(releaser) = &self.releaser {
            // A full/disconnected queue drops the returned frame inline, as
            // before. Do not block on queue capacity or retain extra surfaces
            // when the driver cannot keep up. If worker creation failed, the
            // ordinary field destructor still releases the mapping inline.
            let frame = self.frame.take();
            #[cfg(feature = "amd-native")]
            let frame = frame.or_else(|| self.mapped.take().and_then(Result::ok));
            if let Some(frame) = frame {
                let _ = releaser.sender.as_ref().unwrap().try_send(ReleasedFrame {
                    _frame: frame,
                    #[cfg(feature = "amd-native")]
                    _native: self.native.take(),
                });
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Converter {
    gpu: Option<Gpu>,
    info: Option<video::VideoInfo>,
    disabled: bool,
    checked: bool,
    #[cfg(feature = "amd-native")]
    native_disabled: bool,
    #[cfg(feature = "amd-native")]
    native_checked: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Upload {
    Converted,
    Cpu,
    #[cfg(feature = "amd-native")]
    Pending,
}

impl Converter {
    /// CPU consumers keep conversion off the presentation thread. Crossfades
    /// retain their original CPU blend, so only those frames need GPU readback.
    pub fn rgba(&mut self, source: &P010Frame) -> Result<Bytes, gst::FlowError> {
        #[cfg(feature = "amd-native")]
        if super::native::device_failed() {
            return source.rgba();
        }
        if let Some(pixels) = source.rgba.get() {
            return pixels.clone();
        }
        let frame = source.mapped()?.as_video_frame_ref();
        let info = frame.info();
        if self.info.as_ref() != Some(info) {
            self.info = Some(info.clone());
            let old = self.gpu.take();
            let _ = catch_unwind(AssertUnwindSafe(|| drop(old)));
            self.checked = false;
        }
        if !self.disabled && supports(info) && !frame.is_interlaced() {
            let result: Result<Bytes, String> = catch_unwind(AssertUnwindSafe(|| {
                if self.gpu.is_none() {
                    self.gpu = Some(Gpu::new(info, false)?);
                }
                let pixels = self.gpu.as_ref().unwrap().convert(&frame)?;
                if !self.checked {
                    let reference = source.rgba().map_err(|error| error.to_string())?;
                    if pixels != reference {
                        return Err("GPU pixels differ from videoconvert".into());
                    }
                    self.checked = true;
                    eprintln!("genkan wallpaper: exact GPU conversion for CPU consumers enabled");
                }
                Ok(pixels)
            }))
            .unwrap_or_else(|_| Err("GPU conversion panicked".into()));
            match result {
                Ok(pixels) => {
                    let _ = source.rgba.set(Ok(pixels.clone()));
                    return Ok(pixels);
                }
                Err(error) => self.disable(&error),
            }
        }
        source.rgba()
    }

    /// A busy CPU map/crossfade defers presentation without waiting on it.
    pub fn upload(
        &mut self,
        source: &P010Frame,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        failed: &Arc<AtomicBool>,
        texture: &wgpu::Texture,
    ) -> Result<Upload, String> {
        let info = &source.info;
        // An intervening RGBA frame can resize and replace the renderer's
        // texture even when the next P010 frame has the previous video layout.
        if self.info.as_ref() != Some(info)
            || self.gpu.as_ref().is_some_and(|gpu| gpu.output != *texture)
        {
            self.info = Some(info.clone());
            let old = self.gpu.take();
            let _ = catch_unwind(AssertUnwindSafe(|| drop(old)));
            self.checked = false;
            #[cfg(feature = "amd-native")]
            {
                self.native_checked = false;
            }
        }
        #[cfg(feature = "amd-native")]
        if source
            .native
            .as_ref()
            .is_some_and(|frame| buffer_is_interlaced(&frame.buffer))
        {
            return Ok(Upload::Cpu);
        }
        if !self.disabled
            && supports(info)
            && !source
                .frame
                .as_ref()
                .is_some_and(|frame| frame.is_interlaced())
        {
            let result: Result<Upload, String> = catch_unwind(AssertUnwindSafe(|| {
                if self.gpu.is_none() {
                    self.gpu = Some(Gpu::with_device(
                        info,
                        device.clone(),
                        queue.clone(),
                        failed.clone(),
                        Some(texture.clone()),
                    )?);
                }
                let gpu = self.gpu.as_ref().unwrap();
                #[cfg(feature = "amd-native")]
                'native: {
                    let Some(buffer) = source.native.as_ref().filter(|_| !self.native_disabled)
                    else {
                        break 'native;
                    };
                    let validate = !self.native_checked
                        || super::native::diagnostic("GENKAN_NATIVE_CHECK_EVERY_FRAME");
                    let submission = match gpu.upload_native(buffer, validate) {
                        Ok(Some(submission)) => submission,
                        Ok(None) => break 'native,
                        Err(error) => {
                            // Import support is narrower than ordinary GPU color
                            // conversion. Keep that path on unsupported devices or
                            // layouts, and stop retrying native import on resize.
                            self.native_disabled = true;
                            super::native::disable();
                            eprintln!("genkan wallpaper: {error}; retaining ordinary GPU uploads");
                            if failed.load(Ordering::Acquire) {
                                // No map or submission may follow uncertainty on
                                // this device. Fresh frames recover through SHM.
                                return Err(error);
                            }
                            self.checked = false;
                            break 'native;
                        }
                    };
                    if validate {
                        // The readback copy was part of the exact submission
                        // already confirmed complete, not a second GPU job.
                        let pixels = gpu.read_pixels(submission)?;
                        #[cfg(feature = "wallpaper-test")]
                        let pixels = {
                            let mut pixels = pixels;
                            if std::env::var_os("GENKAN_NATIVE_CORRUPT_CHECK").is_some() {
                                // Negative control changes only validation readback,
                                // never the texture presented to the user.
                                let mut corrupted = pixels.to_vec();
                                corrupted[0] ^= 1;
                                pixels = Bytes::from(corrupted);
                            }
                            pixels
                        };
                        let Some(reference) =
                            source.try_rgba().map_err(|error| error.to_string())?
                        else {
                            return Ok(Upload::Pending);
                        };
                        if pixels != reference {
                            return Err("native import pixels differ from videoconvert".into());
                        }
                        if !self.native_checked {
                            #[cfg(feature = "wallpaper-test")]
                            if let Some(path) = std::env::var_os("GENKAN_NATIVE_CAPTURE") {
                                ::image::save_buffer(
                                    path,
                                    &pixels,
                                    info.width(),
                                    info.height(),
                                    ::image::ColorType::Rgba8,
                                )
                                .map_err(|error| error.to_string())?;
                            }
                            eprintln!("genkan wallpaper: exact native VA/Vulkan handoff enabled");
                        }
                        self.native_checked = true;
                        if super::native::diagnostic("GENKAN_NATIVE_CHECK_EVERY_FRAME") {
                            eprintln!("genkan native pixel match pts={:?}", buffer.buffer.pts());
                        }
                    }
                    return Ok(Upload::Converted);
                }
                #[cfg(feature = "amd-native")]
                let _cpu = if let Some(frame) = &source.native {
                    let Some(guard) = frame.try_cpu() else {
                        return Ok(Upload::Pending);
                    };
                    Some(guard)
                } else {
                    None
                };
                let frame = source
                    .mapped_inner()
                    .map_err(|error| error.to_string())?
                    .as_video_frame_ref();
                if frame.is_interlaced() {
                    return Ok(Upload::Cpu);
                }
                if !self.checked {
                    let pixels = gpu.convert(&frame)?;
                    let reference = source.rgba_inner().map_err(|error| error.to_string())?;
                    if pixels != reference {
                        return Err("GPU pixels differ from videoconvert".into());
                    }
                    self.checked = true;
                    eprintln!("genkan wallpaper: exact GPU-resident color conversion enabled");
                } else {
                    gpu.upload(&frame)?;
                }
                Ok(Upload::Converted)
            }))
            .unwrap_or_else(|_| Err("GPU conversion panicked".into()));
            match result {
                Ok(result) => return Ok(result),
                Err(error) => self.disable(&error),
            }
        }
        Ok(Upload::Cpu)
    }

    fn disable(&mut self, reason: &str) {
        #[cfg(feature = "amd-native")]
        super::native::disable();
        self.disabled = true;
        let gpu = self.gpu.take();
        let _ = catch_unwind(AssertUnwindSafe(|| drop(gpu)));
        eprintln!("genkan wallpaper: {reason}; retaining CPU color conversion");
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        let gpu = self.gpu.take();
        let _ = catch_unwind(AssertUnwindSafe(|| drop(gpu)));
    }
}

#[derive(Clone)]
pub(super) struct Gpu {
    pub(super) device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bindings: wgpu::BindGroup,
    y: wgpu::Buffer,
    uv: wgpu::Buffer,
    output: wgpu::Texture,
    readback: wgpu::Buffer,
    width: u32,
    height: u32,
    strides: [usize; 2],
    output_stride: u32,
    pub(super) failed: Arc<AtomicBool>,
    #[cfg(feature = "amd-native")]
    native_buffers: Option<[ash::vk::Buffer; 2]>,
}

impl Gpu {
    fn new(info: &video::VideoInfo, allow_software: bool) -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            ..Default::default()
        }))
        .map_err(|error| error.to_string())?;
        if !allow_software && adapter.get_info().device_type == wgpu::DeviceType::Cpu {
            return Err("software Vulkan adapter".into());
        }
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("wallpaper color conversion"),
            ..Default::default()
        }))
        .map_err(|error| error.to_string())?;
        let failed = Arc::new(AtomicBool::new(false));
        let lost = failed.clone();
        device.set_device_lost_callback(move |_, _| {
            lost.store(true, Ordering::Relaxed);
        });
        let errors = failed.clone();
        device.on_uncaptured_error(Arc::new(move |_| {
            errors.store(true, Ordering::Relaxed);
        }));
        eprintln!(
            "genkan wallpaper: GPU color conversion on {}",
            adapter.get_info().name
        );
        Self::with_device(info, device, queue, failed, None)
    }

    fn with_device(
        info: &video::VideoInfo,
        device: wgpu::Device,
        queue: wgpu::Queue,
        failed: Arc<AtomicBool>,
        output: Option<wgpu::Texture>,
    ) -> Result<Self, String> {
        let width = info.width();
        let height = info.height();
        let strides = [info.stride()[0] as usize, info.stride()[1] as usize];
        let output_stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let sizes = [
            strides[0] as u64 * height as u64,
            strides[1] as u64 * (height / 2) as u64,
            output_stride as u64 * height as u64,
        ];
        if strides
            .iter()
            .any(|stride| *stride < width as usize * 2 || stride % 4 != 0)
            || sizes
                .iter()
                .any(|size| *size > u64::from(device.limits().max_storage_buffer_binding_size))
        {
            return Err("unsupported conversion buffer layout".into());
        }
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("P010 to RGBA"),
            source: wgpu::ShaderSource::Wgsl(include_str!("p010.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("P010 to RGBA"),
            layout: None,
            module: &shader,
            entry_point: Some("convert"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label, size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let y = buffer(
            "P010 luma",
            sizes[0],
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let uv = buffer(
            "P010 chroma",
            sizes[1],
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        #[cfg(feature = "amd-native")]
        let (y, uv, native_buffers) = if super::native::supported(&device) {
            let native = (|| {
                let y = super::native::storage_buffer(&device, "native P010 luma", sizes[0])?;
                let uv = super::native::storage_buffer(&device, "native P010 chroma", sizes[1])?;
                Ok::<_, String>((y, uv))
            })();
            match native {
                Ok(((y, y_raw), (uv, uv_raw))) => (y, uv, Some([y_raw, uv_raw])),
                Err(error) => {
                    super::native::disable();
                    eprintln!("genkan wallpaper: {error}; retaining ordinary GPU buffers");
                    (y, uv, None)
                }
            }
        } else {
            (y, uv, None)
        };
        let output = output.unwrap_or_else(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("converted RGBA"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Uint,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let readback = buffer(
            "converted RGBA readback",
            sizes[2],
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let parameters: Vec<u8> = [width, height, strides[0] as u32 / 4, strides[1] as u32 / 4]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("conversion layout"),
            contents: &parameters,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let view = output.create_view(&Default::default());
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("conversion buffers"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: y.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uv.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        if let Some(error) = block_on(device.pop_error_scope()) {
            return Err(error.to_string());
        }
        Ok(Self {
            device,
            queue,
            pipeline,
            bindings,
            y,
            uv,
            output,
            readback,
            width,
            height,
            strides,
            output_stride,
            failed,
            #[cfg(feature = "amd-native")]
            native_buffers,
        })
    }

    fn encode(
        &self,
        frame: &video::VideoFrameRef<&gst::BufferRef>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<(), String> {
        if self.failed.load(Ordering::Relaxed) {
            return Err("GPU conversion device failed".into());
        }
        for (index, buffer, rows) in [(0, &self.y, self.height), (1, &self.uv, self.height / 2)] {
            let plane = frame
                .plane_data(index as u32)
                .map_err(|error| error.to_string())?;
            let length = self.strides[index] * rows as usize;
            if frame.plane_stride()[index] as usize != self.strides[index] || plane.len() < length {
                return Err("conversion plane layout changed".into());
            }
            self.queue.write_buffer(buffer, 0, &plane[..length]);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(self.width.div_ceil(16), self.height.div_ceil(16), 1);
        }
        Ok(())
    }

    fn upload(&self, frame: &video::VideoFrameRef<&gst::BufferRef>) -> Result<(), String> {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.encode(frame, &mut encoder)?;
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    #[cfg(feature = "amd-native")]
    fn upload_native(
        &self,
        frame: &Arc<super::native::Frame>,
        readback: bool,
    ) -> Result<Option<wgpu::SubmissionIndex>, String> {
        if self.failed.load(Ordering::Relaxed) {
            return Err("GPU conversion device failed".into());
        }
        let buffers = self
            .native_buffers
            .ok_or("native Vulkan buffers unavailable")?;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let Some(mut import) = super::native::Import::record(
            self,
            &mut encoder,
            frame,
            (self.width, self.height),
            buffers,
            self.strides,
        )?
        else {
            return Ok(None);
        };
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(self.width.div_ceil(16), self.height.div_ceil(16), 1);
        }
        if readback {
            encoder.copy_texture_to_buffer(
                self.output.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(self.output_stride),
                        rows_per_image: Some(self.height),
                    },
                },
                self.output.size(),
            );
        }
        import.arm();
        let submission = self.queue.submit([encoder.finish()]);
        if super::native::diagnostic("GENKAN_NATIVE_SUBMIT_PANIC") {
            panic!("injected panic after native submit, before recording its completion token");
        }
        // Includes optional validation readback. No separate unchecked job can
        // remain pending while the caller falls back to ordinary GPU uploads.
        import.finish(submission.clone())?;
        Ok(Some(submission))
    }

    fn convert(&self, frame: &video::VideoFrameRef<&gst::BufferRef>) -> Result<Bytes, String> {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.encode(frame, &mut encoder)?;
        encoder.copy_texture_to_buffer(
            self.output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.output_stride),
                    rows_per_image: Some(self.height),
                },
            },
            self.output.size(),
        );
        let submission = self.queue.submit([encoder.finish()]);
        self.read_pixels(submission)
    }

    fn read_pixels(&self, submission: wgpu::SubmissionIndex) -> Result<Bytes, String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = sender.send(result);
            });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(1)),
            })
            .map_err(|error| error.to_string())?;
        receiver
            .recv_timeout(Duration::from_secs(1))
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let pixels = super::pack_rgba(
            &self.readback.get_mapped_range(..),
            self.width,
            self.height,
            self.output_stride as i32,
        )
        .ok_or("invalid GPU readback layout")?;
        self.readback.unmap();
        if self.failed.load(Ordering::Relaxed) {
            return Err("GPU conversion device failed".into());
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_texture(gpu: &Gpu, texture: &wgpu::Texture) -> Bytes {
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &gpu.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(gpu.output_stride),
                    rows_per_image: Some(gpu.height),
                },
            },
            texture.size(),
        );
        let submission = gpu.queue.submit([encoder.finish()]);
        gpu.read_pixels(submission).unwrap()
    }

    #[test]
    fn movie_conversion_follows_midstream_caps_changes() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let source = gstreamer_app::AppSrc::builder()
            .format(gst::Format::Time)
            .build();
        let sink = gstreamer_app::AppSink::builder().sync(false).build();
        let rate = gst::ElementFactory::make("videorate").build().unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        pipeline
            .add_many([source.upcast_ref(), &rate, &convert, sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([source.upcast_ref(), &rate, &convert, sink.upcast_ref()]).unwrap();
        let output_rate = gst::Fraction::new(2997, 100);
        configure(&source.static_pad("src").unwrap(), &sink, output_rate);
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut sequence = 0;
        let cases = [
            (4, 4, video::VideoFormat::P01010le),
            (8, 4, video::VideoFormat::P01010le),
            (8, 6, video::VideoFormat::Nv12),
            (4, 2, video::VideoFormat::P01010le),
        ];
        for (width, height, format) in cases {
            let info = video::VideoInfo::builder(format, width, height)
                .fps((30, 1))
                .colorimetry(&"2:3:7:1".parse().unwrap())
                .chroma_site(video::VideoChromaSite::MPEG2)
                .build()
                .unwrap();
            for _ in 0..3 {
                let mut buffer = gst::Buffer::from_mut_slice(vec![0; info.size()]);
                buffer
                    .get_mut()
                    .unwrap()
                    .set_pts(gst::ClockTime::from_nseconds(sequence * 1_000_000_000 / 30));
                buffer
                    .get_mut()
                    .unwrap()
                    .set_duration(gst::ClockTime::from_nseconds(1_000_000_000 / 30));
                source
                    .push_sample(
                        &gst::Sample::builder()
                            .buffer(&buffer)
                            .caps(&info.to_caps().unwrap())
                            .build(),
                    )
                    .unwrap();
                sequence += 1;
            }
        }
        source.end_of_stream().unwrap();
        let mut observed = Vec::new();
        while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) {
            let info = video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
            assert_eq!(info.fps(), output_rate);
            observed.push((info.width(), info.height(), info.format()));
        }
        let eos = sink.is_eos();
        let error = pipeline
            .bus()
            .unwrap()
            .pop_filtered(&[gst::MessageType::Error]);
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(error.is_none(), "{error:?}");
        assert!(eos);
        for (width, height, format) in cases {
            let expected = if format == video::VideoFormat::Nv12 {
                video::VideoFormat::Rgba
            } else {
                format
            };
            assert!(
                observed.contains(&(width, height, expected)),
                "{observed:?}"
            );
        }
    }

    // Run on Vulkan (including lavapipe) explicitly; a missing GPU must not
    // silently turn this differential test into a CPU-vs-CPU comparison.
    #[test]
    #[ignore = "requires a Vulkan adapter"]
    fn p010_gpu_matches_videoconvert() {
        gst::init().unwrap();
        for (width, height) in [
            (2, 2),
            (6, 10),
            (34, 18),
            (62, 18),
            (64, 18),
            (66, 18),
            (128, 66),
            (1920, 1080),
        ] {
            for padding in [0, 16] {
                let strides = [width as i32 * 2 + padding, width as i32 * 2 + padding * 2];
                let offsets = [
                    padding as usize,
                    padding as usize + strides[0] as usize * height as usize,
                ];
                let size = offsets[1] + strides[1] as usize * (height / 2) as usize;
                let info = video::VideoInfo::builder(video::VideoFormat::P01010le, width, height)
                    .fps((30, 1))
                    .colorimetry(&"2:3:7:1".parse().unwrap())
                    .chroma_site(video::VideoChromaSite::MPEG2)
                    .stride(&strides)
                    .offset(&offsets)
                    .size(size)
                    .build()
                    .unwrap();
                assert!(supports(&info));
                let gpu = Gpu::new(&info, true).unwrap();
                let new_texture = || {
                    gpu.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("resident conversion test"),
                        size: wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Uint,
                        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::STORAGE_BINDING,
                        view_formats: &[],
                    })
                };
                let mut texture = new_texture();
                let mut converter = Converter::default();
                for seed in [0u32, 1, 29, 0xdeadbeef] {
                    let mut state = seed;
                    let mut data = vec![0; info.size()];
                    for bytes in data.chunks_exact_mut(2) {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        // Include low-bit garbage: upstream expands the stored word
                        // without masking it. Seed zero checks a constant color.
                        let word = if seed == 29 {
                            state as u16
                        } else {
                            ((state & 1023) as u16) << 6
                        };
                        bytes.copy_from_slice(&word.to_le_bytes());
                    }
                    let mut buffer = gst::Buffer::from_mut_slice(data);
                    video::VideoMeta::add_full(
                        buffer.get_mut().unwrap(),
                        video::VideoFrameFlags::empty(),
                        info.format(),
                        width,
                        height,
                        &offsets,
                        &strides,
                    )
                    .unwrap();
                    let frame =
                        video::VideoFrameRef::from_buffer_ref_readable(&buffer, &info).unwrap();
                    let expected = P010Frame::new(
                        video::VideoFrame::from_buffer_readable(buffer.clone(), &info).unwrap(),
                        None,
                    )
                    .rgba()
                    .unwrap();
                    let actual = gpu.convert(&frame).unwrap();
                    assert_eq!(actual.len(), expected.len());
                    let difference = actual.iter().zip(expected.iter()).position(|(a, b)| a != b);
                    if let Some(index) = difference {
                        panic!("{width}x{height}, seed {seed}, byte {index}: GPU {} != CPU {} ({} differing bytes)", actual[index], expected[index], actual.iter().zip(expected.iter()).filter(|(a, b)| a != b).count());
                    }
                    // Decoder metadata, rather than the packed caps layout,
                    // owns these padded planes and their nonzero offsets.
                    let caps_info = video::VideoInfo::from_caps(&info.to_caps().unwrap()).unwrap();
                    let source = P010Frame::new(
                        video::VideoFrame::from_buffer_readable(buffer.clone(), &caps_info)
                            .unwrap(),
                        None,
                    );
                    if seed == 29 {
                        // Returning from differently sized RGBA frames replaces
                        // the destination without changing the P010 caps.
                        texture = new_texture();
                    }
                    assert_eq!(
                        converter
                            .upload(&source, &gpu.device, &gpu.queue, &gpu.failed, &texture)
                            .unwrap(),
                        Upload::Converted
                    );
                    assert_eq!(
                        read_texture(&gpu, &texture),
                        expected,
                        "resident texture {width}x{height}, seed {seed}"
                    );
                }
            }
        }
        #[cfg(feature = "amd-native")]
        for buffer_only in [false, true] {
            // A VA wrapper has no `source.frame`; effective metadata must
            // still exclude it from the ordinary progressive GPU shader.
            let (mut native, info) =
                super::super::native::tests::frame((0x500, u32::from(buffer_only)));
            let gpu = Gpu::new(&info, true).unwrap();
            let mut converter = Converter::default();
            let progressive = P010Frame::new(
                video::VideoFrame::from_buffer_readable(native.buffer.copy_deep().unwrap(), &info)
                    .unwrap(),
                None,
            );
            assert_eq!(
                converter
                    .upload(
                        &progressive,
                        &gpu.device,
                        &gpu.queue,
                        &gpu.failed,
                        &gpu.output
                    )
                    .unwrap(),
                Upload::Converted
            );
            let buffer = Arc::get_mut(&mut native).unwrap().buffer.get_mut().unwrap();
            if buffer_only {
                buffer.set_video_flags(video::VideoBufferFlags::INTERLACED);
            } else {
                video::VideoMeta::add(
                    buffer,
                    video::VideoFrameFlags::INTERLACED,
                    info.format(),
                    info.width(),
                    info.height(),
                )
                .unwrap();
            }
            let source = P010Frame::native(native, info.clone(), None).unwrap();
            assert_eq!(
                converter
                    .upload(&source, &gpu.device, &gpu.queue, &gpu.failed, &gpu.output)
                    .unwrap(),
                Upload::Cpu
            );
        }
    }
}
