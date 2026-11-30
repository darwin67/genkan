//! Same-device AMD VA/Vulkan handoff with completion-owned surface lifetimes.
use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use ash::vk;
use gstreamer as gst;
use iced::futures::executor::block_on;
use iced::wgpu::{self, hal::api::Vulkan};

unsafe extern "C" {
    fn native_va_identity(
        buffer: *mut gst::ffi::GstBuffer,
        display: *mut usize,
        surface: *mut u32,
    ) -> c_int;
    fn native_va_ready(buffer: *mut gst::ffi::GstBuffer) -> c_int;
    fn native_storage_buffer(
        physical: vk::PhysicalDevice,
        device: vk::Device,
        size: u64,
        buffer: *mut vk::Buffer,
        memory: *mut vk::DeviceMemory,
    ) -> c_int;
    fn native_import_create(
        physical: vk::PhysicalDevice,
        device: vk::Device,
        buffer: *mut gst::ffi::GstBuffer,
        width: u32,
        height: u32,
    ) -> *mut c_void;
    fn native_import_record(
        import: *mut c_void,
        command: vk::CommandBuffer,
        family: u32,
        y: vk::Buffer,
        uv: vk::Buffer,
        y_stride: u32,
        uv_stride: u32,
    );
    fn native_import_destroy(import: *mut c_void);
}

static AVAILABLE: AtomicBool = AtomicBool::new(false);
static DISABLED: AtomicBool = AtomicBool::new(false);
static DEVICE_FAILED: AtomicBool = AtomicBool::new(false);

/// All native submissions reserve this single retirement slot before import.
/// Failure permanently disables new work, even if late completion releases it.
static RETIRED: Mutex<Option<Retired>> = Mutex::new(None);

type SurfaceKey = (usize, u32);
static SOURCES: LazyLock<Mutex<HashMap<SurfaceKey, Weak<Access>>>> = LazyLock::new(Mutex::default);

#[derive(Debug, PartialEq, Eq)]
enum State {
    Idle,
    Mapped,
    Gpu,
    Poisoned,
}

#[derive(Debug)]
struct Access {
    cpu: Mutex<()>,
    state: Mutex<State>,
    changed: Condvar,
    ready: OnceLock<Result<bool, gst::FlowError>>,
    #[cfg(test)]
    waiting: AtomicBool,
}

fn access(key: SurfaceKey) -> Arc<Access> {
    let mut sources = SOURCES.lock().unwrap_or_else(|error| error.into_inner());
    // No registry ownership of a decoder pool or its old surface identities.
    sources.retain(|_, access| access.strong_count() != 0);
    if let Some(access) = sources.get(&key).and_then(Weak::upgrade) {
        return access;
    }
    let access = Arc::new(Access {
        cpu: Mutex::new(()),
        state: Mutex::new(State::Idle),
        changed: Condvar::new(),
        ready: OnceLock::new(),
        #[cfg(test)]
        waiting: AtomicBool::new(false),
    });
    sources.insert(key, Arc::downgrade(&access));
    access
}

#[derive(Debug)]
pub struct Frame {
    // Release access before the final buffer reference can return this surface
    // to the decoder pool and let a new frame reuse its identity.
    access: Arc<Access>,
    pub buffer: gst::Buffer,
}

impl Frame {
    pub fn cpu(&self) -> MutexGuard<'_, ()> {
        self.access.cpu.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn try_cpu(&self) -> Option<MutexGuard<'_, ()>> {
        let cpu = self.access.cpu.try_lock().ok()?;
        if *self.access.state.try_lock().ok()? == State::Gpu {
            return None;
        }
        Some(cpu)
    }

    pub fn ready(&self) -> bool {
        self.access.ready.get() == Some(&Ok(true))
    }

    pub fn valid(&self) -> bool {
        *self.access.state.lock().unwrap_or_else(|e| e.into_inner()) != State::Poisoned
    }

    pub fn map(&self) -> Result<(), gst::FlowError> {
        let state = self.access.state.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if *state == State::Gpu {
            self.access.waiting.store(true, Ordering::Release);
        }
        // A held loop frame can be converted on the source worker while the
        // renderer uses it. Wait only for its finite native submission; never
        // start a map before foreign ownership has been released.
        let (mut state, _) = self
            .access
            .changed
            .wait_timeout_while(state, Duration::from_millis(1500), |state| {
                *state == State::Gpu
            })
            .unwrap_or_else(|e| e.into_inner());
        match *state {
            State::Idle | State::Mapped => {
                // Mapping remains owned through the last wrapper AND deferred
                // unmapping. This surface cannot be imported in that lifetime.
                *state = State::Mapped;
                Ok(())
            }
            State::Gpu | State::Poisoned => Err(gst::FlowError::Error),
        }
    }

    fn claim(&self) -> Option<NativeAccess> {
        if !self.ready() {
            return None;
        }
        let _cpu = self.access.cpu.try_lock().ok()?;
        let mut state = self.access.state.try_lock().ok()?;
        if *state != State::Idle {
            return None;
        }
        *state = State::Gpu;
        Some(NativeAccess(self.access.clone()))
    }
}

struct NativeAccess(Arc<Access>);

impl NativeAccess {
    fn poison(&self) {
        *self.0.state.lock().unwrap_or_else(|e| e.into_inner()) = State::Poisoned;
        self.0.changed.notify_all();
    }
}

impl Drop for NativeAccess {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state == State::Gpu {
            *state = State::Idle;
        }
        self.0.changed.notify_all();
    }
}

pub fn device_failed() -> bool {
    DEVICE_FAILED.load(Ordering::Acquire)
}

pub fn diagnostic(name: &str) -> bool {
    cfg!(feature = "wallpaper-test") && std::env::var_os(name).is_some()
}

pub fn enabled() -> bool {
    !DISABLED.load(Ordering::Acquire) && std::env::var("GENKAN_AMD_NATIVE").as_deref() != Ok("0")
}

pub fn disable() {
    DISABLED.store(true, Ordering::Release);
    AVAILABLE.store(false, Ordering::Release);
}

pub fn prepare(buffer: &gst::BufferRef) -> Result<Option<Arc<Frame>>, gst::FlowError> {
    let mut key = (0, 0);
    // SAFETY: reads allocator/display/surface metadata, without mapping pixels.
    if unsafe { native_va_identity(buffer.as_ptr().cast_mut(), &mut key.0, &mut key.1) } == 0 {
        return Ok(None);
    }
    let access = access(key);
    // Aliases share the original readiness result and ownership state. A
    // retained buffer prevents the decoder recycling this VA surface identity.
    access
        .ready
        .get_or_init(|| {
            if !AVAILABLE.load(Ordering::Acquire) && !device_failed() {
                return Ok(false);
            }
            if diagnostic("GENKAN_NATIVE_READY_TIMEOUT") {
                eprintln!("genkan wallpaper test: rejecting VA frame before readiness/map");
                return Err(gst::FlowError::Error);
            }
            // SAFETY: the immutable buffer stays owned through the finite wait.
            match unsafe { native_va_ready(buffer.as_ptr().cast_mut()) } {
                1 => Ok(true),
                0 if !device_failed() => Ok(false),
                _ => {
                    eprintln!("genkan wallpaper: VA surface did not become ready within 500 ms");
                    Err(gst::FlowError::Error)
                }
            }
        })
        .as_ref()
        .map_err(|error| *error)?;
    let frame = Arc::new(Frame {
        buffer: buffer.to_owned(),
        access,
    });
    if !frame.valid() {
        return Err(gst::FlowError::Error);
    }
    Ok(Some(frame))
}

pub fn device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), String> {
    if device_failed() {
        return Err("native device failed; retaining CPU presentation until restart".into());
    }
    if !enabled() || adapter.get_info().vendor != 0x1002 {
        return block_on(adapter.request_device(descriptor)).map_err(|error| error.to_string());
    }
    match native_device(adapter, descriptor) {
        Ok(device) => {
            AVAILABLE.store(true, Ordering::Release);
            Ok(device)
        }
        Err(error) => {
            eprintln!("genkan wallpaper: {error}; retaining ordinary GPU uploads");
            block_on(adapter.request_device(descriptor)).map_err(|error| error.to_string())
        }
    }
}

fn native_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), String> {
    // SAFETY: the open device belongs to this adapter. We only add supported
    // extensions; HAL still chooses all required features and queue settings.
    unsafe {
        let hal = adapter.as_hal::<Vulkan>().ok_or("not Vulkan")?;
        let available = hal
            .shared_instance()
            .raw_instance()
            .enumerate_device_extension_properties(hal.raw_physical_device())
            .map_err(|error| error.to_string())?;
        let extra = [
            c"VK_KHR_external_memory_fd",
            c"VK_EXT_external_memory_dma_buf",
            c"VK_EXT_image_drm_format_modifier",
            c"VK_EXT_queue_family_foreign",
            c"VK_EXT_physical_device_drm",
        ];
        for name in extra {
            if !available
                .iter()
                .any(|property| std::ffi::CStr::from_ptr(property.extension_name.as_ptr()) == name)
            {
                return Err(format!("native import requires {}", name.to_string_lossy()));
            }
        }
        let opened = hal
            .open_with_callback(
                descriptor.required_features,
                &descriptor.memory_hints,
                Some(Box::new(move |args| {
                    for name in extra {
                        if !args.extensions.contains(&name) {
                            args.extensions.push(name);
                        }
                    }
                })),
            )
            .map_err(|error| error.to_string())?;
        adapter
            .create_device_from_hal::<Vulkan>(opened, descriptor)
            .map_err(|error| error.to_string())
    }
}

pub fn supported(device: &wgpu::Device) -> bool {
    if !enabled() {
        return false;
    }
    // SAFETY: read-only inspection while the wgpu device is borrowed.
    unsafe {
        device.as_hal::<Vulkan>().is_some_and(|hal| {
            hal.enabled_device_extensions()
                .contains(&c"VK_EXT_image_drm_format_modifier")
        })
    }
}

/// The decoder preference must name the importer's exact DRM render device,
/// not just a vendor (there may be several AMD GPUs).
pub fn decode_device(adapter: &wgpu::Adapter, device: &wgpu::Device) -> Option<u64> {
    if adapter.get_info().vendor != 0x1002 || !supported(device) || device_failed() {
        return None;
    }
    // SAFETY: read-only properties of the physical device owned by this HAL.
    unsafe {
        let hal = device.as_hal::<Vulkan>()?;
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        hal.shared_instance()
            .raw_instance()
            .get_physical_device_properties2(hal.raw_physical_device(), &mut properties);
        (drm.has_render != 0)
            .then(|| rustix::fs::makedev(drm.render_major as u32, drm.render_minor as u32))
    }
}

pub fn storage_buffer(
    device: &wgpu::Device,
    label: &'static str,
    size: u64,
) -> Result<(wgpu::Buffer, vk::Buffer), String> {
    if label == "native P010 chroma" && diagnostic("GENKAN_NATIVE_SECOND_PLANE_FAIL") {
        return Err("injected second-plane allocation failure".into());
    }
    // SAFETY: C allocates and binds on this device. Ownership of the buffer
    // and its whole dedicated allocation then transfers to wgpu-hal.
    unsafe {
        let hal = device.as_hal::<Vulkan>().ok_or("not Vulkan")?;
        let mut buffer = vk::Buffer::null();
        let mut memory = vk::DeviceMemory::null();
        let initialized = native_storage_buffer(
            hal.raw_physical_device(),
            hal.raw_device().handle(),
            size,
            &mut buffer,
            &mut memory,
        );
        if initialized == 0 {
            return Err("native storage allocation failed".into());
        }
        let imported = wgpu::hal::vulkan::Buffer::from_raw_managed(buffer, memory, 0, size);
        Ok((
            device.create_buffer_from_hal::<Vulkan>(
                imported,
                &wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
            ),
            buffer,
        ))
    }
}

struct Retired {
    raw: NonNull<c_void>,
    owner: super::gpu_conversion::Gpu,
    access: NativeAccess,
    _frame: Arc<Frame>,
    completion: Option<wgpu::SubmissionIndex>,
}

// SAFETY: the mutex transfers exclusive ownership after recording. Vulkan
// images/allocations are never accessed concurrently; GStreamer references and
// wgpu owners are thread-safe. Only confirmed completion permits destruction.
unsafe impl Send for Retired {}

pub struct Import {
    value: Option<Retired>,
    slot: MutexGuard<'static, Option<Retired>>,
    submitted: bool,
}

impl Import {
    pub(super) fn record(
        owner: &super::gpu_conversion::Gpu,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Arc<Frame>,
        size: (u32, u32),
        buffers: [vk::Buffer; 2],
        strides: [usize; 2],
    ) -> Result<Option<Self>, String> {
        let slot = RETIRED.lock().unwrap_or_else(|error| error.into_inner());
        if !enabled() || slot.is_some() || !frame.valid() {
            return Err("native handoff disabled".into());
        }
        let Some(access) = frame.claim() else {
            // CPU mapping/crossfade wins without disabling future imports.
            return Ok(None);
        };
        // SAFETY: source preparation waited for decode. C retains the source, checks exact layer
        // formats/modifiers and imports on this device. C brackets the native
        // copy with barriers back to the compute pass's STORAGE_READ state.
        unsafe {
            let hal = owner.device.as_hal::<Vulkan>().ok_or("not Vulkan")?;
            let raw = NonNull::new(native_import_create(
                hal.raw_physical_device(),
                hal.raw_device().handle(),
                frame.buffer.as_ptr().cast_mut(),
                size.0,
                size.1,
            ))
            .ok_or("VA DMA-BUF import failed")?;
            let value = Self {
                value: Some(Retired {
                    raw,
                    owner: owner.clone(),
                    _frame: frame.clone(),
                    completion: None,
                    access,
                }),
                slot,
                submitted: false,
            };
            encoder.as_hal_mut::<Vulkan, _, _>(|command| {
                let command = command.ok_or("not a Vulkan command encoder")?;
                native_import_record(
                    raw.as_ptr(),
                    command.raw_handle(),
                    hal.queue_family_index(),
                    buffers[0],
                    buffers[1],
                    strides[0] as u32,
                    strides[1] as u32,
                );
                Ok::<_, String>(())
            })?;
            Ok(Some(value))
        }
    }

    pub fn arm(&mut self) {
        // Mark before submit so even a backend panic cannot free in-flight VA memory.
        self.submitted = true;
    }

    pub fn finish(mut self, submission: wgpu::SubmissionIndex) -> Result<(), String> {
        let value = self.value.as_mut().unwrap();
        // A submit error can invoke wgpu's handler and still return an index.
        // Such an index is not a trustworthy completion token.
        if value.owner.failed.load(Ordering::Acquire) {
            return Err("native submission failed".into());
        }
        value.completion = Some(submission.clone());
        if diagnostic("GENKAN_NATIVE_LATE_COMPLETION") {
            return Err("injected uncertain completion with exact submission retained".into());
        }
        let status = value
            .owner
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(1)),
            })
            .map_err(|error| error.to_string())?;
        if !status.wait_finished() {
            return Err("native submission is still pending".into());
        }
        self.submitted = false;
        Ok(())
    }
}

impl Drop for Import {
    fn drop(&mut self) {
        let value = self.value.take().unwrap();
        if self.submitted {
            DEVICE_FAILED.store(true, Ordering::Release);
            disable();
            value.access.poison();
            value.owner.failed.store(true, Ordering::Release);
            // Includes Device AND Queue and all destination/output owners.
            // Dropping the last Queue while work is pending would wait/panic.
            *self.slot = Some(value);
            eprintln!("genkan wallpaper: native completion uncertain; stopping GPU presentation");
            // No join on shutdown and no perpetual poller. Unknown submissions
            // or work still pending after this bounded observation stay owned
            // until process exit; there can never be a second retired bundle.
            let _ = std::thread::Builder::new()
                .name("wallpaper-retire".into())
                .spawn(|| {
                    for _ in 0..120 {
                        std::thread::sleep(Duration::from_millis(250));
                        let mut slot = RETIRED.lock().unwrap_or_else(|error| error.into_inner());
                        let Some(value) = slot.as_ref() else {
                            return;
                        };
                        let Some(index) = value.completion.clone() else {
                            return;
                        };
                        let complete = catch_unwind(AssertUnwindSafe(|| {
                            value
                                .owner
                                .device
                                .poll(wgpu::PollType::Wait {
                                    submission_index: Some(index),
                                    timeout: Some(Duration::ZERO),
                                })
                                .is_ok_and(|status| status.wait_finished())
                        }))
                        .unwrap_or(false);
                        if complete {
                            let value = slot.take().unwrap();
                            drop(slot);
                            // SAFETY: this exact submission, including the foreign
                            // ownership release, completed. Destroy children first.
                            unsafe { native_import_destroy(value.raw.as_ptr()) };
                            drop(value);
                            eprintln!("genkan wallpaper: retired native submission completed");
                            return;
                        }
                    }
                });
        } else {
            // SAFETY: never submitted, or the exact submission finished.
            unsafe { native_import_destroy(value.raw.as_ptr()) };
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::wallpaper::gpu_conversion::{FrameReleaser, P010Frame};
    use gstreamer_video as video;
    use gstreamer_video::prelude::VideoBufferExt;

    // Synthetic VA identities exercise ownership without pretending to test a
    // driver. Pixel conversion and shared GstMemory are real GStreamer objects.
    pub(crate) fn frame(key: SurfaceKey) -> (Arc<Frame>, video::VideoInfo) {
        gst::init().unwrap();
        let info = video::VideoInfo::builder(video::VideoFormat::P01010le, 6, 4)
            .colorimetry(&"2:3:7:1".parse().unwrap())
            .chroma_site(video::VideoChromaSite::MPEG2)
            .build()
            .unwrap();
        let data = (0..info.size() / 2)
            .flat_map(|i| (((i * 73 + 64) % 1024) as u16 * 64).to_le_bytes())
            .collect::<Vec<_>>();
        let access = access(key);
        access.ready.set(Ok(true)).unwrap();
        (
            Arc::new(Frame {
                access,
                buffer: gst::Buffer::from_mut_slice(data),
            }),
            info,
        )
    }

    #[test]
    fn aliased_cpu_crossfade_waits_for_native_completion_or_rejects_poison() {
        for poison in [false, true] {
            let key = (0x100, u32::from(poison));
            let (original, info) = frame(key);
            let reference = P010Frame::new(
                video::VideoFrame::from_buffer_readable(original.buffer.clone(), &info).unwrap(),
                None,
            )
            .rgba()
            .unwrap();
            let alias = Arc::new(Frame {
                access: access(key),
                buffer: original
                    .buffer
                    .copy_region(gst::BUFFER_COPY_ALL, ..)
                    .unwrap(),
            });
            let image = Arc::new(P010Frame::native(alias.clone(), info, None).unwrap());
            let native = original.claim().unwrap();
            assert_eq!(image.try_rgba().unwrap(), None);
            let worker = {
                let image = image.clone();
                std::thread::spawn(move || image.rgba())
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while !original.access.waiting.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            // Acquiring this mutex after the notification proves the worker
            // reached the condvar wait and released it, with GPU ownership.
            assert_eq!(*original.access.state.lock().unwrap(), State::Gpu);
            assert!(!worker.is_finished());
            if poison {
                native.poison();
            }
            drop(native);
            let result = worker.join().unwrap();
            if poison {
                assert_eq!(result, Err(gst::FlowError::Error));
                assert_eq!(image.try_rgba(), Err(gst::FlowError::Error));
                // A new wrapper cannot clear poison while the source lives.
                let third = Frame {
                    access: access(key),
                    buffer: original.buffer.clone(),
                };
                assert_eq!(third.map(), Err(gst::FlowError::Error));
                assert!(third.claim().is_none());
            } else {
                assert_eq!(result.unwrap(), reference);
                assert!(original.claim().is_none());
                drop(image);
                // The other wrapper still owns the shared mapped state.
                assert!(alias.claim().is_none());
            }
        }
    }

    #[test]
    fn busy_cpu_source_defers_presentation_without_disabling_other_sources() {
        let (frame, info) = frame((0x200, 1));
        let image = P010Frame::native(frame.clone(), info, None).unwrap();
        let cpu = frame.cpu();
        assert_eq!(image.try_rgba().unwrap(), None);
        assert!(frame.claim().is_none());
        let (other, _) = self::frame((0x200, 2));
        assert!(other.claim().is_some());
        let (other_display, _) = self::frame((0x201, 1));
        assert!(other_display.claim().is_some());
        drop(cpu);
        assert!(image.try_rgba().unwrap().is_some());
    }

    #[test]
    fn interlaced_metadata_excludes_native_ownership_with_progressive_caps() {
        let (mut frame, info) = frame((0x400, 1));
        video::VideoMeta::add(
            Arc::get_mut(&mut frame).unwrap().buffer.get_mut().unwrap(),
            video::VideoFrameFlags::INTERLACED,
            info.format(),
            info.width(),
            info.height(),
        )
        .unwrap();
        assert_eq!(
            info.interlace_mode(),
            video::VideoInterlaceMode::Progressive
        );
        assert!(!frame
            .buffer
            .video_flags()
            .contains(video::VideoBufferFlags::INTERLACED));
        let image = P010Frame::native(frame.clone(), info, None).unwrap();
        assert!(frame.claim().is_none());
        assert!(image.rgba().is_ok());
    }

    #[test]
    fn deferred_unmap_releases_identity_before_decoder_can_recycle_buffer() {
        let key = (0x300, 1);
        let (frame, info) = frame(key);
        let owner = Arc::downgrade(&frame.access);
        let releaser = FrameReleaser::new().unwrap();
        let (entered, resume) = releaser.hold_next_release();
        let image = P010Frame::native(frame.clone(), info, Some(releaser.clone())).unwrap();
        assert!(image.rgba().is_ok());
        drop(frame);
        drop(image);
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        // The release worker owns the still-mapped VideoFrame. Delaying its
        // unmap must retain the shared identity and exclude native import.
        let held = owner.upgrade().unwrap();
        assert!(Arc::ptr_eq(&held, &access(key)));
        assert_eq!(*held.state.lock().unwrap(), State::Mapped);
        drop(held);
        resume.send(()).unwrap();
        // Joining the release worker includes the real VideoFrame unmap and
        // its native owner; no access entry may retain a decoder surface.
        drop(releaser);
        assert!(owner.upgrade().is_none());
        assert!(access(key).ready.get().is_none());
        let (recycled, _) = self::frame(key);
        assert!(recycled.claim().is_some());
    }
}
