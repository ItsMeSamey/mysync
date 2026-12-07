//! Explicit one-shot readback for an application-owned, no-account diagnostic.
//! Disabled unless the application arms it; never selects another graphics backend.
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Configuration {
    pub window_key: String,
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub alpha_mode: String,
    pub present_mode: String,
    pub supported_usages: u32,
    pub configured_usages: u32,
}

#[derive(Clone, Debug)]
pub struct Readback {
    pub configuration: Configuration,
    pub padded_bytes_per_row: u32,
    pub render_submission: String,
    pub copy_submission: String,
    pub rgba: Vec<u8>,
    pub frame_present_called: bool,
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub stage: &'static str,
    pub reason: String,
    pub configuration: Option<Configuration>,
}

type Completion = Box<dyn FnOnce(Result<Readback, Failure>) + Send>;
struct Request {
    target: Option<String>,
    configuration: Option<(Configuration, wgpu::TextureFormat)>,
    completion: Completion,
}
impl Request {
    fn bind_target(&mut self, key: String) -> Result<(), &'static str> {
        if self.target.is_some() { return Err("Diagnostic window was already requested"); }
        if self.configuration.is_none() { return Err("No wgpu surface configuration callback was observed"); }
        if !self.configuration.as_ref().is_some_and(|(config, _)| config.window_key == key) {
            return Err("Requested live window differs from the configured surface");
        }
        self.target = Some(key);
        Ok(())
    }
}
static REQUEST: OnceLock<Mutex<Option<Request>>> = OnceLock::new();

/// The caller must validate its fresh owned no-account fixture before arming.
/// This can succeed only once in a process, including after cancellation/failure.
pub fn arm(completion: impl FnOnce(Result<Readback, Failure>) + Send + 'static) -> Result<(), &'static str> {
    REQUEST.set(Mutex::new(Some(Request {
        target: None, configuration: None, completion: Box::new(completion),
    }))).map_err(|_| "Surface diagnostic was already selected")
}

/// Called only after the application has checked its ready Welcome state and
/// obtained this live window's raw-window-handle key through the normal UI API.
pub fn request(window_key: String) {
    let Some(state) = REQUEST.get() else { return };
    let mut state = state.lock().expect("surface diagnostic state");
    if let Some(request) = state.as_mut() {
        if request.target.is_some() { return; }
        if let Err(error) = request.bind_target(window_key) {
            let request = state.take().unwrap(); drop(state);
            fail(request, "window_binding", error); return;
        }
    }
}

pub fn cancel(reason: &'static str) {
    let request = REQUEST.get().and_then(|state| state.lock().expect("surface diagnostic state").take());
    if let Some(request) = request { fail(request, "cancelled", reason); }
}

fn fail(request: Request, stage: &'static str, reason: impl Into<String>) {
    (request.completion)(Err(Failure {
        stage, reason: reason.into(), configuration: request.configuration.map(|value| value.0),
    }));
}

pub(crate) fn window_key(window: &impl crate::graphics::compositor::Window) -> Option<String> {
    let enabled = REQUEST.get().is_some_and(|state| state.lock().expect("surface diagnostic state").is_some());
    enabled.then(|| window.window_handle().ok().map(|handle| format!("{:?}", handle.as_raw()))).flatten()
}

pub(crate) fn configure(
    key: Option<&str>, surface: &wgpu::Surface<'_>, adapter: &wgpu::Adapter,
    config: &mut wgpu::SurfaceConfiguration,
) {
    let Some(state) = REQUEST.get() else { return };
    let mut guard = state.lock().expect("surface diagnostic state");
    let Some(request) = guard.as_mut() else { return };
    let Some(key) = key else {
        let request = guard.take().unwrap(); drop(guard);
        fail(request, "configuration", "Owned window handle unavailable"); return;
    };
    if request.configuration.as_ref().is_some_and(|(old, _)| old.window_key != key) {
        let request = guard.take().unwrap(); drop(guard);
        fail(request, "configuration", "A second surface cannot consume the selected diagnostic"); return;
    }
    let capabilities = surface.get_capabilities(adapter);
    let supported = capabilities.usages.contains(wgpu::TextureUsages::COPY_SRC);
    let valid = layout(config.width, config.height, config.format, u64::MAX).is_ok();
    let usage = if supported && valid { config.usage | wgpu::TextureUsages::COPY_SRC } else { config.usage };
    request.configuration = Some((Configuration {
        window_key: key.into(), width: config.width, height: config.height,
        format: format!("{:?}", config.format), alpha_mode: format!("{:?}", config.alpha_mode),
        present_mode: format!("{:?}", config.present_mode), supported_usages: capabilities.usages.bits(),
        configured_usages: usage.bits(),
    }, config.format));
    if !supported || !valid {
        let request = guard.take().unwrap(); drop(guard);
        fail(request, "capability", if !supported { "Selected surface does not support COPY_SRC" } else { "Selected surface format or size exceeds diagnostic bounds" });
        return;
    }
    config.usage = usage;
}

fn layout(width: u32, height: u32, format: wgpu::TextureFormat, limit: u64) -> Result<(u32, u64), &'static str> {
    if !matches!(format, wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb
        | wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb) {
        return Err("Unsupported source texture format");
    }
    if width == 0 || height == 0 || width > 4096 || height > 4096 { return Err("Surface dimensions out of bounds"); }
    let row = width.checked_mul(4).and_then(|n| n.checked_add(255)).map(|n| n & !255).ok_or("Row overflow")?;
    let bytes = u64::from(row).checked_mul(u64::from(height)).ok_or("Buffer overflow")?;
    if bytes > 16 * 1024 * 1024 || bytes > limit { return Err("Staging buffer exceeds bound"); }
    Ok((row, bytes))
}

fn take_target(state: &mut Option<Request>, key: &str) -> Option<Request> {
    if state.as_ref().is_some_and(|request| request.target.as_deref() == Some(key)) { state.take() } else { None }
}

pub(crate) struct Pending {
    request: Request,
    buffer: wgpu::Buffer,
    device: wgpu::Device,
    index: wgpu::SubmissionIndex,
    render_index: String,
    copy_index: String,
    row: u32,
    format: wgpu::TextureFormat,
}

pub(crate) fn copy(
    key: Option<&str>, device: &wgpu::Device, queue: &wgpu::Queue,
    texture: &wgpu::Texture, render_index: &wgpu::SubmissionIndex,
) -> Option<Pending> {
    let state = REQUEST.get()?;
    let key = key?;
    // Claim once, before allocating/submitting; no lock crosses GPU calls or callbacks.
    let request = take_target(&mut state.lock().expect("surface diagnostic state"), key)?;
    let Some((configuration, format)) = request.configuration.as_ref() else {
        fail(request, "copy", "No supported configured surface"); return None;
    };
    if configuration.window_key != key || texture.width() != configuration.width
        || texture.height() != configuration.height || texture.format() != *format
        || texture.depth_or_array_layers() != 1 || texture.sample_count() != 1
        || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
        fail(request, "copy", "Acquired texture does not match the selected surface configuration"); return None;
    }
    let (row, bytes) = match layout(texture.width(), texture.height(), *format, device.limits().max_buffer_size) {
        Ok(value) => value, Err(error) => { fail(request, "copy", error); return None; }
    };
    let format = *format;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("owned surface readback"), size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("owned surface copy") });
    encoder.copy_texture_to_buffer(texture.as_image_copy(), wgpu::TexelCopyBufferInfo {
        buffer: &buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None },
    }, texture.size());
    let index = queue.submit([encoder.finish()]);
    Some(Pending { request, buffer, device: device.clone(), copy_index: format!("{index:?}"), index,
        render_index: format!("{render_index:?}"), row, format })
}

impl Pending {
    /// Called only after the same acquired frame's present() returned. This does
    /// not imply scanout or a raw Vulkan result. No application mutex is held.
    pub(crate) fn finish(self) {
        let slice = self.buffer.slice(..);
        let (sender, receiver) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| { let _ = sender.send(result); });
        let poll = self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(self.index), timeout: Some(Duration::from_secs(2)),
        });
        if let Err(error) = poll {
            self.buffer.unmap();
            fail(self.request, "mapping_wait", format!("{error:?}; copy submitted, completion not qualified")); return;
        }
        match receiver.try_recv() {
            Ok(Ok(())) => {},
            other => {
                self.buffer.unmap();
                fail(self.request, "mapping_callback", format!("{other:?}")); return;
            }
        }
        let configuration = self.request.configuration.as_ref().unwrap().0.clone();
        let mapped = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity(configuration.width as usize * configuration.height as usize * 4);
        for row in mapped.chunks_exact(self.row as usize) {
            rgba.extend_from_slice(&row[..configuration.width as usize * 4]);
        }
        if matches!(self.format, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb) {
            for pixel in rgba.chunks_exact_mut(4) { pixel.swap(0, 2); }
        }
        drop(mapped); self.buffer.unmap();
        (self.request.completion)(Ok(Readback {
            configuration, padded_bytes_per_row: self.row, render_submission: self.render_index,
            copy_submission: self.copy_index, rgba, frame_present_called: true,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn layout_checks_format_bounds_padding_and_device_limit() {
        assert_eq!(layout(65, 2, wgpu::TextureFormat::Bgra8UnormSrgb, 1024), Ok((512, 1024)));
        assert_eq!(layout(1920, 2160, wgpu::TextureFormat::Bgra8UnormSrgb, 16 * 1024 * 1024), Ok((7680, 16_588_800)));
        for (w, h, f, limit) in [(0, 1, wgpu::TextureFormat::Rgba8Unorm, 4096),
            (4097, 1, wgpu::TextureFormat::Rgba8Unorm, u64::MAX),
            (1920, 2185, wgpu::TextureFormat::Rgba8Unorm, u64::MAX),
            (64, 1, wgpu::TextureFormat::Rgba16Float, u64::MAX),
            (65, 2, wgpu::TextureFormat::Rgba8Unorm, 1023)] {
            assert!(layout(w, h, f, limit).is_err());
        }
    }
    #[test] fn another_window_cannot_consume_and_matching_window_is_once_only() {
        let mut state = Some(Request { target: Some("owned".into()), configuration: None, completion: Box::new(|_| {}) });
        assert!(take_target(&mut state, "other").is_none()); assert!(state.is_some());
        assert!(take_target(&mut state, "owned").is_some()); assert!(take_target(&mut state, "owned").is_none());
    }
    #[test] fn request_rejects_missing_or_wrong_configuration_and_cannot_rebind() {
        let mut request = Request { target: None, configuration: None, completion: Box::new(|_| {}) };
        assert_eq!(request.bind_target("owned".into()), Err("No wgpu surface configuration callback was observed"));
        request.configuration = Some((Configuration {
            window_key: "owned".into(), width: 64, height: 64, format: "Rgba8Unorm".into(),
            alpha_mode: "Opaque".into(), present_mode: "Fifo".into(), supported_usages: 17, configured_usages: 17,
        }, wgpu::TextureFormat::Rgba8Unorm));
        assert!(request.bind_target("other".into()).is_err()); assert!(request.target.is_none());
        assert!(request.bind_target("owned".into()).is_ok());
        assert!(request.bind_target("replacement".into()).is_err());
        assert_eq!(request.target.as_deref(), Some("owned"));
    }
}
