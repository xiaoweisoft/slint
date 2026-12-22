// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use std::num::NonZeroU32;
use std::rc::Rc;
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

use glutin::{
    config::GetGlConfig,
    context::{ContextApi, ContextAttributesBuilder},
    display::GetGlDisplay,
    prelude::*,
    surface::{SurfaceAttributesBuilder, WindowSurface},
};
use i_slint_core::api::{
    GraphicsAPI, PhysicalSize as PhysicalWindowSize, ProjectiveTransformCost, Window,
};
use i_slint_core::graphics::{BorrowedOpenGLTexture, RequestedGraphicsAPI, RequestedOpenGLVersion};
use i_slint_core::partial_renderer::DirtyRegion;
use i_slint_core::platform::PlatformError;

use crate::SkiaSharedContext;

pub(crate) struct SharedOpenGLContext {
    #[allow(dead_code)]
    raw_display: raw_window_handle::RawDisplayHandle,
    // Drop Skia's DirectContext before the EGLContext and EGLConfig.
    gr_context: RefCell<skia_safe::gpu::DirectContext>,
    glutin_context: glutin::context::PossiblyCurrentContext,
    #[allow(dead_code)]
    config: glutin::config::Config,
    fb_info: skia_safe::gpu::gl::FramebufferInfo,
    current_surface_id: Cell<u64>,
    next_surface_id: Cell<u64>,
    projective_transform_cost: ProjectiveTransformCost,
}

impl SharedOpenGLContext {
    fn alloc_surface_id(&self) -> u64 {
        let id = self.next_surface_id.get().wrapping_add(1).max(1);
        self.next_surface_id.set(id);
        id
    }

    fn make_current(
        &self,
        surface_id: u64,
        glutin_surface: &glutin::surface::Surface<glutin::surface::WindowSurface>,
    ) -> Result<(), PlatformError> {
        let was_current_surface = self.current_surface_id.get();
        if !self.glutin_context.is_current() || was_current_surface != surface_id {
            self.glutin_context.make_current(glutin_surface).map_err(
                |glutin_error| -> PlatformError {
                    format!("Skia Renderer: Error making context current: {glutin_error}").into()
                },
            )?;
            self.current_surface_id.set(surface_id);
            if was_current_surface != surface_id {
                // Re-sync Skia's cached GL state for the newly bound default
                // framebuffer while retaining all compiled GLSL shaders and
                // uploaded glyph/image atlases.
                self.gr_context.borrow_mut().reset(None);
            }
        }
        Ok(())
    }
}

impl Drop for SharedOpenGLContext {
    fn drop(&mut self) {
        if !self.glutin_context.is_current() {
            self.gr_context.borrow_mut().abandon();
        }
    }
}

/// This surface type renders into the given window with OpenGL, using glutin and glow libraries.
pub struct OpenGLSurface {
    fb_info: skia_safe::gpu::gl::FramebufferInfo,
    surface: RefCell<Option<skia_safe::Surface>>,
    shared: Rc<SharedOpenGLContext>,
    surface_id: u64,
    #[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
    wayland_handles: Option<(*mut std::ffi::c_void, *mut std::ffi::c_void)>,
    glutin_surface: glutin::surface::Surface<glutin::surface::WindowSurface>,
}

#[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
fn wayland_handles_from_raw(
    raw_display: raw_window_handle::RawDisplayHandle,
    raw_window: raw_window_handle::RawWindowHandle,
) -> Option<(*mut std::ffi::c_void, *mut std::ffi::c_void)> {
    match (raw_display, raw_window) {
        (
            raw_window_handle::RawDisplayHandle::Wayland(display),
            raw_window_handle::RawWindowHandle::Wayland(window),
        ) => Some((display.display.as_ptr(), window.surface.as_ptr())),
        _ => None,
    }
}

/// Detach any committed buffer from a Wayland surface (`wl_surface.attach(NULL)`
/// + `wl_surface.commit()` + `wl_display_flush()`) before `eglDestroySurface`.
///
/// On Mali Wayland WSI, `eglDestroySurface` blocks in `ppoll(wl_fd, 1s)` per
/// unreleased `wl_buffer` waiting for `wl_buffer.release`. Because Slint
/// destroys the renderer surface before `winit` drops the `wl_surface`, a
/// compositor (such as wlroots `wlr_scene_surface`) still holds the last
/// committed `wl_buffer` locked until the surface is detached or destroyed,
/// causing 1-2 s UI freezes on window hide/close.
#[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
unsafe fn detach_wayland_surface_before_egl_destroy(
    wl_display: *mut std::ffi::c_void,
    wl_surface: *mut std::ffi::c_void,
) {
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    #[repr(C)]
    union WlArgument {
        i: i32,
        o: *mut c_void,
    }

    #[derive(Clone, Copy)]
    struct WaylandDetachFns {
        marshal_array: unsafe extern "C" fn(*mut c_void, u32, *mut WlArgument),
        display_flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    const RTLD_LAZY: c_int = 0x0001;
    const RTLD_NOLOAD: c_int = 0x0004;
    const WL_SURFACE_ATTACH: u32 = 1;
    const WL_SURFACE_COMMIT: u32 = 6;

    static WAYLAND_FNS: OnceLock<Option<WaylandDetachFns>> = OnceLock::new();
    let Some(fns) = WAYLAND_FNS.get_or_init(|| {
        // wayland-sys / libloading opens libwayland-client.so.0 with RTLD_LOCAL,
        // so dlsym(RTLD_DEFAULT, ...) returns NULL unless we fetch the already-
        // loaded library handle with RTLD_NOLOAD first.
        let handle = dlopen(c"libwayland-client.so.0".as_ptr(), RTLD_LAZY | RTLD_NOLOAD);
        let marshal_sym = dlsym(handle, c"wl_proxy_marshal_array".as_ptr());
        let flush_sym = dlsym(handle, c"wl_display_flush".as_ptr());
        if marshal_sym.is_null() || flush_sym.is_null() {
            return None;
        }
        Some(WaylandDetachFns {
            marshal_array: std::mem::transmute(marshal_sym),
            display_flush: std::mem::transmute(flush_sym),
        })
    }) else {
        return;
    };

    let mut attach_args =
        [WlArgument { o: std::ptr::null_mut() }, WlArgument { i: 0 }, WlArgument { i: 0 }];
    (fns.marshal_array)(wl_surface, WL_SURFACE_ATTACH, attach_args.as_mut_ptr());
    (fns.marshal_array)(wl_surface, WL_SURFACE_COMMIT, std::ptr::null_mut());
    let _ = (fns.display_flush)(wl_display);
}

fn projective_transform_cost_for_gpu(
    is_android: bool,
    vendor: &str,
    renderer: &str,
) -> ProjectiveTransformCost {
    if is_android && vendor == "ARM" && renderer.starts_with("Mali-G52") {
        ProjectiveTransformCost::Unsupported
    } else {
        ProjectiveTransformCost::ExactProjective
    }
}

impl super::Surface for OpenGLSurface {
    fn new(
        shared_context: &SkiaSharedContext,
        window_handle: Arc<dyn raw_window_handle::HasWindowHandle + Send + Sync>,
        display_handle: Arc<dyn raw_window_handle::HasDisplayHandle + Send + Sync>,
        size: PhysicalWindowSize,
        requested_graphics_api: Option<RequestedGraphicsAPI>,
    ) -> Result<Self, PlatformError> {
        #[cfg(all(not(target_os = "apple"), not(target_family = "windows"), skia_backend_opengl))]
        if requested_graphics_api.is_none() {
            if let Ok(surface) = Self::new_shared(
                shared_context,
                window_handle.clone(),
                display_handle.clone(),
                size,
            ) {
                return Ok(surface);
            }
        }
        let _ = shared_context;
        Self::new_with_config(
            window_handle,
            display_handle,
            size,
            requested_graphics_api.as_ref().map(TryInto::try_into).transpose()?,
            glutin::config::ConfigTemplateBuilder::new(),
            None,
        )
    }

    fn name(&self) -> &'static str {
        "opengl"
    }

    fn projective_transform_cost(&self) -> ProjectiveTransformCost {
        self.shared.projective_transform_cost
    }

    fn with_graphics_api(&self, callback: &mut dyn FnMut(GraphicsAPI<'_>)) {
        let api = GraphicsAPI::NativeOpenGL {
            get_proc_address: &|name| {
                self.shared.glutin_context.display().get_proc_address(name) as *const _
            },
        };
        callback(api)
    }

    fn with_active_surface(&self, callback: &mut dyn FnMut()) -> Result<(), PlatformError> {
        self.ensure_context_current()?;
        callback();
        Ok(())
    }

    fn render(
        &self,
        _window: &Window,
        size: PhysicalWindowSize,
        callback: &dyn Fn(
            &skia_safe::Canvas,
            Option<&mut skia_safe::gpu::DirectContext>,
            u8,
        ) -> Option<DirtyRegion>,
        pre_present_callback: &RefCell<Option<Box<dyn FnMut()>>>,
    ) -> Result<(), PlatformError> {
        self.ensure_context_current()?;

        let current_context = &self.shared.glutin_context;

        let gr_context = &mut self.shared.gr_context.borrow_mut();

        let mut surface_slot = self.surface.borrow_mut();
        let surface = surface_slot.as_mut().ok_or_else(|| {
            PlatformError::Other("Skia OpenGL Renderer: surface already released".into())
        })?;

        let width = size.width.try_into().ok();
        let height = size.height.try_into().ok();

        if let Some((width, height)) = width.zip(height) {
            if width != surface.width() || height != surface.height() {
                *surface = Self::create_internal_surface(
                    self.fb_info,
                    current_context,
                    gr_context,
                    width,
                    height,
                )?;
            }
        }

        let skia_canvas = surface.canvas();

        skia_canvas.save();
        callback(
            skia_canvas,
            Some(gr_context),
            u8::try_from(self.glutin_surface.buffer_age()).unwrap_or_default(),
        );
        skia_canvas.restore();

        if let Some(pre_present_callback) = pre_present_callback.borrow_mut().as_mut() {
            pre_present_callback();
        }

        self.glutin_surface.swap_buffers(current_context).map_err(|glutin_error| {
            format!("Skia OpenGL Renderer: Error swapping buffers: {glutin_error}").into()
        })
    }

    fn resize_event(&self, size: PhysicalWindowSize) -> Result<(), PlatformError> {
        self.ensure_context_current()?;

        if let Some((width, height)) = size.width.try_into().ok().zip(size.height.try_into().ok()) {
            self.glutin_surface.resize(&self.shared.glutin_context, width, height);
        }

        Ok(())
    }

    fn bits_per_pixel(&self) -> Result<u8, PlatformError> {
        let config = self.shared.glutin_context.config();
        let rgb_bits = match config.color_buffer_type() {
            Some(glutin::config::ColorBufferType::Rgb { r_size, g_size, b_size }) => {
                r_size + g_size + b_size
            }
            other @ _ => {
                return Err(format!(
                    "Skia OpenGL Renderer: unsupported color buffer {other:?} encountered"
                )
                .into());
            }
        };
        Ok(rgb_bits + config.alpha_size())
    }

    fn import_opengl_texture(
        &self,
        canvas: &skia_safe::Canvas,
        BorrowedOpenGLTexture { texture_id, size, origin, .. }: &BorrowedOpenGLTexture,
    ) -> Option<skia_safe::Image> {
        unsafe {
            let mut texture_info = skia_safe::gpu::gl::TextureInfo::from_target_and_id(
                glow::TEXTURE_2D,
                texture_id.get(),
            );
            texture_info.format = glow::RGBA8;
            let backend_texture = skia_safe::gpu::backend_textures::make_gl(
                (size.width as _, size.height as _),
                skia_safe::gpu::Mipmapped::No,
                texture_info,
                "Borrowed GL texture",
            );
            skia_safe::image::Image::from_texture(
                canvas.recording_context().as_mut().unwrap(),
                &backend_texture,
                match origin {
                    i_slint_core::graphics::BorrowedOpenGLTextureOrigin::TopLeft => {
                        skia_safe::gpu::SurfaceOrigin::TopLeft
                    }
                    i_slint_core::graphics::BorrowedOpenGLTextureOrigin::BottomLeft => {
                        skia_safe::gpu::SurfaceOrigin::BottomLeft
                    }
                    _ => unimplemented!(
                        "internal error: missing implementation for BorrowedOpenGLTextureOrigin"
                    ),
                },
                skia_safe::ColorType::RGBA8888,
                skia_safe::AlphaType::Unpremul,
                None,
            )
        }
    }
}

impl OpenGLSurface {
    #[cfg(all(not(target_os = "apple"), not(target_family = "windows"), skia_backend_opengl))]
    fn new_shared(
        shared_context: &SkiaSharedContext,
        window_handle: Arc<dyn raw_window_handle::HasWindowHandle>,
        display_handle: Arc<dyn raw_window_handle::HasDisplayHandle>,
        size: PhysicalWindowSize,
    ) -> Result<Self, PlatformError> {
        let raw_display = display_handle
            .display_handle()
            .map_err(|e| format!("error obtaining display handle for skia opengl renderer: {e}"))?
            .as_raw();

        if let Some(shared) = shared_context.0.opengl_context.borrow().clone() {
            if shared.raw_display == raw_display {
                let width_nz: NonZeroU32 = size.width.try_into().map_err(|_| {
                    format!(
                        "Attempting to create window surface with an invalid width: {}",
                        size.width
                    )
                })?;
                let height_nz: NonZeroU32 = size.height.try_into().map_err(|_| {
                    format!(
                        "Attempting to create window surface with an invalid height: {}",
                        size.height
                    )
                })?;
                let window_raw = window_handle
                    .window_handle()
                    .map_err(|e| {
                        format!("error obtaining window handle for skia opengl renderer: {e}")
                    })?
                    .as_raw();
                let attrs = SurfaceAttributesBuilder::<WindowSurface>::new()
                    .build(window_raw, width_nz, height_nz);
                let glutin_surface = unsafe {
                    shared
                        .config
                        .display()
                        .create_window_surface(&shared.config, &attrs)
                        .map_err(|e| format!("Error creating shared OpenGL window surface: {e}"))?
                };
                let surface_id = shared.alloc_surface_id();
                shared.make_current(surface_id, &glutin_surface)?;
                glutin_surface.resize(&shared.glutin_context, width_nz, height_nz);
                glutin_surface
                    .set_swap_interval(
                        &shared.glutin_context,
                        glutin::surface::SwapInterval::Wait(NonZeroU32::new(1).unwrap()),
                    )
                    .ok();

                let width_i32: i32 = size.width.try_into().map_err(|e| {
                    format!("Attempting to create window surface with invalid width: {e}")
                })?;
                let height_i32: i32 = size.height.try_into().map_err(|e| {
                    format!("Attempting to create window surface with invalid height: {e}")
                })?;
                let skia_surface = {
                    let mut gr_context = shared.gr_context.borrow_mut();
                    Self::create_internal_surface(
                        shared.fb_info,
                        &shared.glutin_context,
                        &mut gr_context,
                        width_i32,
                        height_i32,
                    )?
                };
                return Ok(Self {
                    fb_info: shared.fb_info,
                    surface: RefCell::new(Some(skia_surface)),
                    shared,
                    surface_id,
                    #[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
                    wayland_handles: wayland_handles_from_raw(raw_display, window_raw),
                    glutin_surface,
                });
            }
        }

        let created = Self::new_with_config(
            window_handle,
            display_handle,
            size,
            None,
            glutin::config::ConfigTemplateBuilder::new(),
            None,
        )?;
        let mut slot = shared_context.0.opengl_context.borrow_mut();
        if slot.is_none() {
            *slot = Some(created.shared.clone());
        }
        Ok(created)
    }

    pub fn new_with_config(
        window_handle: Arc<dyn raw_window_handle::HasWindowHandle>,
        display_handle: Arc<dyn raw_window_handle::HasDisplayHandle>,
        size: PhysicalWindowSize,
        requested_opengl_version: Option<RequestedOpenGLVersion>,
        config_builder: glutin::config::ConfigTemplateBuilder,
        config_filter: Option<&dyn Fn(&glutin::config::Config) -> bool>,
    ) -> Result<Self, PlatformError> {
        let width: std::num::NonZeroU32 = size.width.try_into().map_err(|_| {
            format!("Attempting to create window surface with an invalid width: {}", size.width)
        })?;
        let height: std::num::NonZeroU32 = size.height.try_into().map_err(|_| {
            format!("Attempting to create window surface with an invalid height: {}", size.height)
        })?;

        let window_handle = window_handle
            .window_handle()
            .map_err(|e| format!("error obtaining window handle for skia opengl renderer: {e}"))?;
        let display_handle = display_handle
            .display_handle()
            .map_err(|e| format!("error obtaining display handle for skia opengl renderer: {e}"))?;
        let raw_display = display_handle.as_raw();

        let (current_glutin_context, glutin_surface) = Self::init_glutin(
            window_handle,
            display_handle,
            width,
            height,
            requested_opengl_version,
            config_builder,
            config_filter,
        )?;

        glutin_surface.resize(&current_glutin_context, width, height);

        let (fb_info, projective_transform_cost) = {
            use glow::HasContext;

            let gl = unsafe {
                glow::Context::from_loader_function_cstr(|name| {
                    current_glutin_context.display().get_proc_address(name) as *const _
                })
            };
            let fboid = unsafe { gl.get_parameter_i32(glow::FRAMEBUFFER_BINDING) };
            let vendor = unsafe { gl.get_parameter_string(glow::VENDOR) };
            let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };

            let fb_info = skia_safe::gpu::gl::FramebufferInfo {
                fboid: fboid.try_into().map_err(|_| {
                    "Skia Renderer: Internal error, framebuffer binding returned signed id"
                        .to_string()
                })?,
                format: skia_safe::gpu::gl::Format::RGBA8.into(),
                ..Default::default()
            };
            (
                fb_info,
                projective_transform_cost_for_gpu(cfg!(target_os = "android"), &vendor, &renderer),
            )
        };

        let gl_interface = skia_safe::gpu::gl::Interface::new_load_with_cstr(|name| {
            current_glutin_context.display().get_proc_address(name) as *const _
        })
        .ok_or_else(|| {
            "Skia Renderer: Internal Error: Could not create OpenGL Interface".to_string()
        })?;

        let mut gr_context =
            skia_safe::gpu::direct_contexts::make_gl(gl_interface, None).ok_or_else(|| {
                "Skia Renderer: Internal Error: Could not create Skia Direct Context from GL interface".to_string()
            })?;
        crate::apply_configured_resource_cache_limit(&mut gr_context);

        let width: i32 = size.width.try_into().map_err(|e| {
                format!("Attempting to create window surface with width that doesn't fit into non-zero i32: {e}")
            })?;
        let height: i32 = size.height.try_into().map_err(|e| {
                format!(
                    "Attempting to create window surface with height that doesn't fit into non-zero i32: {e}"
                )
            })?;

        let surface = Self::create_internal_surface(
            fb_info,
            &current_glutin_context,
            &mut gr_context,
            width,
            height,
        )?;
        let config = current_glutin_context.config();
        let surface_id = 1;
        let shared = Rc::new(SharedOpenGLContext {
            raw_display,
            gr_context: RefCell::new(gr_context),
            glutin_context: current_glutin_context,
            config,
            fb_info,
            current_surface_id: Cell::new(surface_id),
            next_surface_id: Cell::new(surface_id),
            projective_transform_cost,
        });

        Ok(Self {
            fb_info,
            surface: RefCell::new(Some(surface)),
            shared,
            surface_id,
            #[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
            wayland_handles: wayland_handles_from_raw(raw_display, window_handle.as_raw()),
            glutin_surface,
        })
    }

    fn init_glutin(
        _window_handle: raw_window_handle::WindowHandle<'_>,
        _display_handle: raw_window_handle::DisplayHandle<'_>,
        width: NonZeroU32,
        height: NonZeroU32,
        requested_opengl_version: Option<RequestedOpenGLVersion>,
        config_template_builder: glutin::config::ConfigTemplateBuilder,
        config_filter: Option<&dyn Fn(&glutin::config::Config) -> bool>,
    ) -> Result<
        (
            glutin::context::PossiblyCurrentContext,
            glutin::surface::Surface<glutin::surface::WindowSurface>,
        ),
        PlatformError,
    > {
        cfg_if::cfg_if! {
            if #[cfg(target_os = "macos")] {
                let display_api_preference = glutin::display::DisplayApiPreference::Cgl;
            } else if #[cfg(not(target_family = "windows"))] {
                let display_api_preference = glutin::display::DisplayApiPreference::Egl;
            } else {
                let display_api_preference = glutin::display::DisplayApiPreference::EglThenWgl(Some(_window_handle.as_raw()));
            }
        }

        let gl_display = unsafe {
            glutin::display::Display::new(_display_handle.as_raw(), display_api_preference)
                .map_err(|glutin_error| {
                    format!(
                        "Error creating glutin display for native display {:?}: {}",
                        _display_handle.as_raw(),
                        glutin_error
                    )
                })?
        };

        // On macOS, there's only one GL config and that's initialized based on the values in the config template
        // builder. So if that one has transparency enabled, it'll show up in the config, and will be set on the
        // context later. So we must enable it here, there's no way of enabling it later.
        // On EGL/GLX/WGL there are system provided configs that may or may not support transparency. Here in case
        // the system doesn't support transparency, we want to fall back to a config that doesn't - better than not
        // rendering anything at all. So we don't want to limit the configurations we get to see early on.
        // Commented out due to https://github.com/rust-windowing/glutin/issues/1640
        #[cfg(target_os = "macos")]
        let config_template_builder = config_template_builder.with_transparency(true);

        // Upstream advises to use this only on Windows.
        #[cfg(target_family = "windows")]
        let config_template_builder =
            config_template_builder.compatible_with_native_window(_window_handle.as_raw());

        let config_template = config_template_builder.build();

        let config = unsafe {
            gl_display
                .find_configs(config_template)
                .map_err(|e| format!("Could not find valid OpenGL display configurations: {e}"))?
                .filter(|config| config_filter.as_ref().map_or(true, |filter_fn| filter_fn(config)))
                .reduce(|accum, config| {
                    // Prefer transparent configs, then lowest MSAA sample count,
                    // then smallest depth buffer (Skia 2D does not need depth
                    // and avoiding accidental MSAA/depth saves Mali GPU RAM).
                    let accum_key = (
                        !accum.supports_transparency().unwrap_or(false),
                        accum.num_samples(),
                        accum.depth_size(),
                    );
                    let config_key = (
                        !config.supports_transparency().unwrap_or(false),
                        config.num_samples(),
                        config.depth_size(),
                    );

                    if config_key < accum_key { config } else { accum }
                })
                .ok_or("Unable to find suitable GL config")?
        };

        let requested_opengl_version =
            requested_opengl_version.unwrap_or(RequestedOpenGLVersion::OpenGLES(Some((3, 0))));
        let preferred_context_attributes = match requested_opengl_version {
            RequestedOpenGLVersion::OpenGL(version) => {
                let version =
                    version.map(|(major, minor)| glutin::context::Version { major, minor });
                ContextAttributesBuilder::new()
                    .with_context_api(ContextApi::OpenGl(version))
                    .build(Some(_window_handle.as_raw()))
            }
            RequestedOpenGLVersion::OpenGLES(version) => {
                let version =
                    version.map(|(major, minor)| glutin::context::Version { major, minor });

                ContextAttributesBuilder::new()
                    .with_context_api(ContextApi::Gles(version))
                    .build(Some(_window_handle.as_raw()))
            }
        };

        let gles2_fallback_context_attributes = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(Some(glutin::context::Version {
                major: 2,
                minor: 0,
            })))
            .build(Some(_window_handle.as_raw()));

        let fallback_context_attributes =
            ContextAttributesBuilder::new().build(Some(_window_handle.as_raw()));

        let not_current_gl_context = unsafe {
            gl_display
                .create_context(&config, &preferred_context_attributes)
                .or_else(|_| gl_display.create_context(&config, &gles2_fallback_context_attributes))
                .or_else(|_| gl_display.create_context(&config, &fallback_context_attributes))
                .map_err(|e| format!("Error creating OpenGL context: {e}"))
        }?;

        let attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            _window_handle.as_raw(),
            width,
            height,
        );

        let surface = unsafe {
            config
                .display()
                .create_window_surface(&config, &attrs)
                .map_err(|e| format!("Error creating OpenGL window surface: {e}"))?
        };

        let context = not_current_gl_context.make_current(&surface)
            .map_err(|glutin_error: glutin::error::Error| -> PlatformError {
                format!("FemtoVG Renderer: Failed to make newly created OpenGL context current: {glutin_error}")
                .into()
        })?;

        // Align the GL layer to the top-left, so that resizing only invalidates the bottom/right
        // part of the window.
        #[cfg(target_os = "macos")]
        if let raw_window_handle::RawWindowHandle::AppKit(raw_window_handle::AppKitWindowHandle {
            ns_view,
            ..
        }) = _window_handle.as_raw()
        {
            let ns_view: &objc2_app_kit::NSView = unsafe { ns_view.cast().as_ref() };
            ns_view.setLayerContentsPlacement(objc2_app_kit::NSViewLayerContentsPlacement::TopLeft);
        }

        // Sanity check, as all this might succeed on Windows without working GL drivers, but this will fail:
        if context
            .display()
            .get_proc_address(&std::ffi::CString::new("glCreateShader").unwrap())
            .is_null()
        {
            return Err(
                "Failed to initialize OpenGL driver: Could not locate glCreateShader symbol"
                    .to_string()
                    .into(),
            );
        }

        // Try to default to vsync and ignore if the driver doesn't support it.
        surface
            .set_swap_interval(
                &context,
                glutin::surface::SwapInterval::Wait(NonZeroU32::new(1).unwrap()),
            )
            .ok();

        Ok((context, surface))
    }

    fn create_internal_surface(
        fb_info: skia_safe::gpu::gl::FramebufferInfo,
        gl_context: &glutin::context::PossiblyCurrentContext,
        gr_context: &mut skia_safe::gpu::DirectContext,
        width: i32,
        height: i32,
    ) -> Result<skia_safe::Surface, PlatformError> {
        let config = gl_context.config();

        let backend_render_target = skia_safe::gpu::backend_render_targets::make_gl(
            (width, height),
            Some(config.num_samples() as _),
            config.stencil_size() as _,
            fb_info,
        );
        match skia_safe::gpu::surfaces::wrap_backend_render_target(
            gr_context,
            &backend_render_target,
            skia_safe::gpu::SurfaceOrigin::BottomLeft,
            skia_safe::ColorType::RGBA8888,
            None,
            None,
        ) {
            Some(surface) => Ok(surface),
            None => {
                Err("Skia OpenGL Renderer: Failed to allocate internal backend rendering target"
                    .into())
            }
        }
    }

    fn ensure_context_current(&self) -> Result<(), PlatformError> {
        self.shared.make_current(self.surface_id, &self.glutin_surface)
    }
}

impl Drop for OpenGLSurface {
    fn drop(&mut self) {
        // Make sure this surface is current before flushing pending Skia work
        // and releasing the backend render-target wrapper, then detach the
        // shared EGLContext so destroying this WindowSurface never tears down
        // the shared DirectContext or an actively bound EGLSurface.
        if self.ensure_context_current().is_ok() {
            {
                let mut gr_context = self.shared.gr_context.borrow_mut();
                gr_context.flush_and_submit();
                self.surface.borrow_mut().take();
                // Reclaim unlocked GPU textures/FBOs left by the closed window
                // (keeping Mali GPU RAM bounded) while preserving the shared
                // EGLContext and Skia's compiled GLSL ProgramCache.
                gr_context
                    .purge_unlocked_resources(skia_safe::gpu::PurgeResourceOptions::AllResources);
            }
            if self.shared.current_surface_id.get() == self.surface_id {
                let _ = self.shared.glutin_context.make_not_current_in_place();
                self.shared.current_surface_id.set(0);
            }
        } else {
            self.surface.borrow_mut().take();
            if Rc::strong_count(&self.shared) == 1 {
                i_slint_core::debug_log!(
                    "Skia OpenGL Renderer warning: Failed to make context current for destruction - considering context abandoned."
                );
                self.shared.gr_context.borrow_mut().abandon();
            } else if self.shared.current_surface_id.get() == self.surface_id {
                self.shared.current_surface_id.set(0);
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-opengl"))]
        if let Some((wl_display, wl_surface)) = self.wayland_handles {
            unsafe {
                detach_wayland_surface_before_egl_destroy(wl_display, wl_surface);
            }
        }
    }
}

#[cfg(test)]
mod projective_cost_tests {
    use super::*;

    #[test]
    fn affected_android_gpu_disables_projective_rendering() {
        assert_eq!(
            projective_transform_cost_for_gpu(true, "ARM", "Mali-G52"),
            i_slint_core::api::ProjectiveTransformCost::Unsupported
        );
        assert_eq!(
            projective_transform_cost_for_gpu(true, "Qualcomm", "Adreno (TM) 640"),
            i_slint_core::api::ProjectiveTransformCost::ExactProjective
        );
    }
}
