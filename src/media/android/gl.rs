//! Drawing pictures of the screen, or a test pattern, into the surface of the
//! encoder, with OpenGL ES 2.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::codec::Surface;
use super::ffi::{self, AHardwareBuffer};

type Handle = *mut c_void;

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetDisplay(native: Handle) -> Handle;
    fn eglInitialize(display: Handle, major: *mut i32, minor: *mut i32) -> u32;
    fn eglChooseConfig(
        display: Handle,
        attributes: *const i32,
        configs: *mut Handle,
        size: i32,
        count: *mut i32,
    ) -> u32;
    fn eglCreateContext(d: Handle, config: Handle, share: Handle, attributes: *const i32)
    -> Handle;
    fn eglCreateWindowSurface(
        display: Handle,
        config: Handle,
        window: *mut ffi::ANativeWindow,
        attributes: *const i32,
    ) -> Handle;
    fn eglMakeCurrent(display: Handle, draw: Handle, read: Handle, context: Handle) -> u32;
    fn eglSwapInterval(display: Handle, interval: i32) -> u32;
    fn eglSwapBuffers(display: Handle, surface: Handle) -> u32;
    fn eglDestroySurface(display: Handle, surface: Handle) -> u32;
    fn eglDestroyContext(display: Handle, context: Handle) -> u32;
    fn eglReleaseThread() -> u32;
    fn eglGetError() -> i32;
    fn eglGetProcAddress(name: *const c_char) -> Handle;
}

#[link(name = "GLESv2")]
unsafe extern "C" {
    fn glCreateShader(kind: u32) -> u32;
    fn glShaderSource(shader: u32, count: i32, text: *const *const c_char, length: *const i32);
    fn glCompileShader(shader: u32);
    fn glCreateProgram() -> u32;
    fn glAttachShader(program: u32, shader: u32);
    fn glBindAttribLocation(program: u32, index: u32, name: *const c_char);
    fn glLinkProgram(program: u32);
    fn glGetProgramiv(program: u32, name: u32, value: *mut i32);
    fn glUseProgram(program: u32);
    fn glGetUniformLocation(program: u32, name: *const c_char) -> i32;
    fn glUniform1f(location: i32, value: f32);
    fn glGenTextures(count: i32, textures: *mut u32);
    fn glBindTexture(target: u32, texture: u32);
    fn glTexParameteri(target: u32, name: u32, value: i32);
    fn glEnableVertexAttribArray(index: u32);
    fn glVertexAttribPointer(
        index: u32,
        size: i32,
        kind: u32,
        normalized: u8,
        stride: i32,
        data: *const c_void,
    );
    fn glViewport(x: i32, y: i32, width: i32, height: i32);
    fn glClear(buffers: u32);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
    fn glGetError() -> u32;
}

/// Functions that are not in the libraries.
struct Extensions {
    presentation_time: unsafe extern "C" fn(Handle, Handle, i64) -> u32,
    client_buffer: unsafe extern "C" fn(*const AHardwareBuffer) -> Handle,
    create_image: unsafe extern "C" fn(Handle, Handle, u32, Handle, *const i32) -> Handle,
    destroy_image: unsafe extern "C" fn(Handle, Handle) -> u32,
    image_to_texture: unsafe extern "C" fn(u32, Handle),
}

impl Extensions {
    #[allow(clippy::missing_transmute_annotations)] // they are above
    fn load() -> Result<Self> {
        let find = |name: &CStr| {
            // SAFETY: a C string
            let f = unsafe { eglGetProcAddress(name.as_ptr()) };
            ensure!(!f.is_null(), "OpenGL has no {}", name.to_string_lossy());
            Ok(f)
        };
        // SAFETY: these are the types of the functions with these names
        unsafe {
            use std::mem::transmute;
            Ok(Self {
                presentation_time: transmute(find(c"eglPresentationTimeANDROID")?),
                client_buffer: transmute(find(c"eglGetNativeClientBufferANDROID")?),
                create_image: transmute(find(c"eglCreateImageKHR")?),
                destroy_image: transmute(find(c"eglDestroyImageKHR")?),
                image_to_texture: transmute(find(c"glEGLImageTargetTexture2DOES")?),
            })
        }
    }
}

const VERTICES: &CStr = c"
attribute vec4 corner;
varying vec2 at;
void main() {
    gl_Position = vec4(corner.xy, 0.0, 1.0);
    at = corner.zw;
}";

const SCREEN: &CStr = c"
#extension GL_OES_EGL_image_external : require
precision highp float;
uniform samplerExternalOES picture;
varying vec2 at;
void main() {
    gl_FragColor = vec4(texture2D(picture, at).rgb, 1.0);
}";

/// Similar colors that change all the time, to go easy on displays.
const PATTERN: &CStr = c"
precision highp float;
uniform float phase;
varying vec2 at;
void main() {
    vec3 wave = sin(6.2832 * (at.x * 3.0 + at.y + phase) + vec3(0.0, 0.7, 1.4));
    gl_FragColor = vec4(0.45 + 0.12 * wave, 1.0);
}";

const TEXTURE_EXTERNAL: u32 = 0x8d65;

/// The part of a picture to show: left, top, right, bottom, from 0 to 1.
pub type Part = [f32; 4];

pub const WHOLE: Part = [0.0, 0.0, 1.0, 1.0];

/// Buffers of the screen to keep textures for; more than there are.
const CACHED: usize = 8;

/// Draws into a surface; belongs to the thread that created it.
pub struct Painter {
    extensions: Extensions,
    display: Handle,
    context: Handle,
    target: Handle,
    phase: i32,
    /// Buffers of the screen as images for OpenGL. The buffers are reused, so
    /// these are made only once. The references keep their addresses unique.
    images: Vec<(*mut AHardwareBuffer, Handle)>,
    _surface: Surface,
}

fn egl_error(what: &str) -> anyhow::Error {
    // SAFETY: no arguments
    anyhow::anyhow!("OpenGL cannot {what} (error {:#x})", unsafe {
        eglGetError()
    })
}

impl Painter {
    /// For pictures of the screen, or else for the test pattern.
    pub fn new(surface: Surface, (width, height): (u32, u32), screen: bool) -> Result<Self> {
        const NONE: i32 = 0x3038;
        #[rustfmt::skip]
        let wanted = [
            0x3024, 8, 0x3023, 8, 0x3022, 8, // red, green, blue
            0x3033, 4, // window surfaces
            0x3040, 4, // OpenGL ES 2
            0x3142, 1, // EGL_RECORDABLE_ANDROID
            NONE,
        ];
        let extensions = Extensions::load()?;
        // SAFETY: valid pointers, lists end with NONE. What was created is
        // destroyed on drop.
        unsafe {
            let display = eglGetDisplay(null_mut());
            if eglInitialize(display, null_mut(), null_mut()) == 0 {
                return Err(egl_error("start"));
            }
            let (mut config, mut count) = (null_mut(), 0);
            let ok = eglChooseConfig(display, wanted.as_ptr(), &mut config, 1, &mut count);
            if ok == 0 || count == 0 {
                bail!("OpenGL cannot draw for encoders");
            }
            let version = [0x3098, 2, NONE];
            let mut painter = Self {
                extensions,
                display,
                context: eglCreateContext(display, config, null_mut(), version.as_ptr()),
                target: eglCreateWindowSurface(display, config, surface.as_ptr(), [NONE].as_ptr()),
                phase: -1,
                images: Vec::with_capacity(CACHED),
                _surface: surface,
            };
            let (target, context) = (painter.target, painter.context);
            if eglMakeCurrent(display, target, target, context) == 0 {
                return Err(egl_error("draw for the encoder"));
            }
            // The capture sets the pace
            eglSwapInterval(display, 0);
            let program = program(if screen { SCREEN } else { PATTERN })?;
            glUseProgram(program);
            painter.phase = glGetUniformLocation(program, c"phase".as_ptr());
            if screen {
                let mut texture = 0;
                glGenTextures(1, &mut texture);
                glBindTexture(TEXTURE_EXTERNAL, texture);
                for (name, value) in [
                    (0x2800, 0x2601), // enlarge and reduce: linear
                    (0x2801, 0x2601),
                    (0x2802, 0x812f), // clamp to the edges
                    (0x2803, 0x812f),
                ] {
                    glTexParameteri(TEXTURE_EXTERNAL, name, value);
                }
            }
            glViewport(0, 0, width as i32, height as i32);
            glEnableVertexAttribArray(0);
            Ok(painter)
        }
    }

    /// Draw a part of a picture of the screen.
    ///
    /// # Safety
    /// The buffer must be valid.
    pub unsafe fn draw(
        &mut self,
        buffer: *mut AHardwareBuffer,
        part: Part,
        time: Duration,
    ) -> Result<()> {
        // SAFETY: valid buffer; the image is destroyed with its reference
        unsafe {
            let known = self.images.iter().find(|(b, _)| *b == buffer);
            let image = match known {
                Some(&(_, image)) => image,
                None => {
                    if self.images.len() == CACHED {
                        self.forget_images();
                    }
                    const NATIVE_BUFFER: u32 = 0x3140;
                    let client = (self.extensions.client_buffer)(buffer);
                    let image = (self.extensions.create_image)(
                        self.display,
                        null_mut(),
                        NATIVE_BUFFER,
                        client,
                        null(),
                    );
                    if image.is_null() {
                        return Err(egl_error("use the picture of the screen"));
                    }
                    ffi::AHardwareBuffer_acquire(buffer);
                    self.images.push((buffer, image));
                    image
                }
            };
            (self.extensions.image_to_texture)(TEXTURE_EXTERNAL, image);
        }
        self.finish(part, time)
    }

    pub fn draw_pattern(&mut self, time: Duration) -> Result<()> {
        // SAFETY: the location is one of the current program
        unsafe { glUniform1f(self.phase, (time.as_secs_f64() / 2.0).fract() as f32) };
        self.finish(WHOLE, time)
    }

    pub fn draw_black(&mut self, time: Duration) -> Result<()> {
        const COLORS: u32 = 0x4000;
        // SAFETY: plain value; clears to black unless told otherwise
        unsafe { glClear(COLORS) };
        self.submit(time)
    }

    /// Fill the surface and hand it to the encoder.
    fn finish(&mut self, [left, top, right, bottom]: Part, time: Duration) -> Result<()> {
        #[rustfmt::skip]
        let corners: [f32; 16] = [
            -1.0,  1.0, left,  top,
            -1.0, -1.0, left,  bottom,
             1.0,  1.0, right, top,
             1.0, -1.0, right, bottom,
        ];
        const FLOAT: u32 = 0x1406;
        const TRIANGLE_STRIP: u32 = 5;
        // SAFETY: four corners of four values each, read before this returns
        unsafe {
            glVertexAttribPointer(0, 4, FLOAT, 0, 16, corners.as_ptr().cast());
            glDrawArrays(TRIANGLE_STRIP, 0, 4);
        }
        self.submit(time)
    }

    /// Hand what was drawn to the encoder.
    fn submit(&mut self, time: Duration) -> Result<()> {
        // SAFETY: display and target are ours
        unsafe {
            let error = glGetError();
            ensure!(error == 0, "OpenGL cannot draw (error {error:#x})");
            (self.extensions.presentation_time)(self.display, self.target, time.as_nanos() as i64);
            if eglSwapBuffers(self.display, self.target) == 0 {
                return Err(egl_error("hand a picture to the encoder"));
            }
        }
        Ok(())
    }

    fn forget_images(&mut self) {
        for (buffer, image) in self.images.drain(..) {
            // SAFETY: both are ours
            unsafe {
                (self.extensions.destroy_image)(self.display, image);
                ffi::AHardwareBuffer_release(buffer);
            }
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        self.forget_images();
        // SAFETY: ours; null handles are only errors. The display stays: others
        // in this process may use it.
        unsafe {
            eglMakeCurrent(self.display, null_mut(), null_mut(), null_mut());
            eglDestroySurface(self.display, self.target);
            eglDestroyContext(self.display, self.context);
            eglReleaseThread();
        }
    }
}

/// Lives as long as the context.
fn program(fragments: &CStr) -> Result<u32> {
    const VERTEX_SHADER: u32 = 0x8b31;
    const FRAGMENT_SHADER: u32 = 0x8b30;
    const LINK_STATUS: u32 = 0x8b82;
    // SAFETY: valid pointers to C strings
    unsafe {
        let program = glCreateProgram();
        for (kind, text) in [(VERTEX_SHADER, VERTICES), (FRAGMENT_SHADER, fragments)] {
            let shader = glCreateShader(kind);
            glShaderSource(shader, 1, &text.as_ptr(), null());
            glCompileShader(shader);
            glAttachShader(program, shader);
        }
        glBindAttribLocation(program, 0, c"corner".as_ptr());
        glLinkProgram(program);
        let mut linked = 0;
        glGetProgramiv(program, LINK_STATUS, &mut linked);
        (linked != 0)
            .then_some(program)
            .context("OpenGL does not accept our shaders")
    }
}
