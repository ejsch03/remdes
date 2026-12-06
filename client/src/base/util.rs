use crate::*;
#[cfg(debug_assertions)]
use glow::HasContext;

pub fn init() -> Result<(
    sdl2::Sdl,
    sdl2::VideoSubsystem,
    View,
    sdl2::EventSubsystem,
    sdl2::EventPump,
    sdl2::video::GLContext,
    glow::Context,
)> {
    // Windows, too, shall leave scaling for the display to this program: what it stretches
    // is blurry.
    sdl2::hint::set("SDL_WINDOWS_DPI_AWARENESS", "permonitorv2");
    sdl2::hint::set("SDL_WINDOWS_DPI_SCALING", "1");
    // While the viewer controls the sharer, Alt+Tab is the sharer's: SDL's own minimizes a
    // full screen window that grabs the keyboard (the hint's name is SDL 2's and SDL 3's).
    sdl2::hint::set("SDL_ALLOW_ALT_TAB_WHILE_GRABBED", "0");
    // Game controllers' buttons go by where they are, as the sharer's Xbox controller has
    // them (SDL 2 would make a Switch controller's A, on the right, the bottom one).
    sdl2::hint::set("SDL_GAMECONTROLLER_USE_BUTTON_LABELS", "0");
    // On X11 too, the window's OpenGL shall be EGL's, as on Wayland: only EGL shows VA-API's
    // pictures where they are (see `Dmabufs`). If there's an EGL at all.
    // SAFETY: a library that's meant to be loaded this way.
    #[cfg(not(any(windows, target_os = "macos")))]
    if !unsafe { libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_LAZY) }.is_null() {
        sdl2::hint::set("SDL_VIDEO_X11_FORCE_EGL", "1"); // SDL 2
        sdl2::hint::set("SDL_VIDEO_FORCE_EGL", "1"); // SDL 3, under sdl2-compat
    }
    let sdl = sdl2::init().map_err(|e| anyhow!(e))?;
    let video = sdl.video().map_err(|e| anyhow!(e))?;

    let gl_attr = video.gl_attr();
    gl_attr.set_context_profile(sdl2::video::GLProfile::Core);
    gl_attr.set_context_version(4, 6);

    let (width, height) = video.display_bounds(0).map_err(|e| anyhow!(e))?.size();

    let window = video
        .window(
            "remdes",
            (width as f32 / 1.4) as u32,
            (height as f32 / 1.4) as u32,
        )
        .resizable()
        .position_centered()
        .allow_highdpi()
        .opengl()
        .build()
        .map_err(|e| anyhow!(e))?;

    // Create the GL context (makes it current for this thread)
    let gl_context = window.gl_create_context().map_err(|e| anyhow!(e))?;

    // immediate mode: show each frame as soon as it's decoded, without waiting for vsync
    if let Err(e) = video.gl_set_swap_interval(SwapInterval::Immediate) {
        eprintln!("Frames will wait for the display: {e}");
    }

    let ev = sdl.event().map_err(|e| anyhow!(e))?;
    let ep = sdl.event_pump().map_err(|e| anyhow!(e))?;

    // Register custom event type for payloads
    ev.register_custom_event::<UserEvent>()
        .map_err(|e| anyhow!(e))?;

    #[allow(unused_mut)] // mutated in debug builds only
    let mut gl = unsafe {
        glow::Context::from_loader_function(|s| video.gl_get_proc_address(s) as *const _)
    };

    #[cfg(debug_assertions)]
    unsafe {
        gl.enable(glow::DEBUG_OUTPUT);
        gl.debug_message_callback(|source, ty, id, severity, msg| match severity {
            glow::DEBUG_SEVERITY_LOW => {
                log::info!("GL {{ src: {source}, ty: {ty}, id: {id} }} {msg}")
            }
            glow::DEBUG_SEVERITY_MEDIUM => {
                log::warn!("GL {{ src: {source}, ty: {ty}, id: {id} }} {msg}")
            }
            glow::DEBUG_SEVERITY_HIGH => {
                log::error!("GL {{ src: {source}, ty: {ty}, id: {id} }} {msg}")
            }
            glow::DEBUG_SEVERITY_NOTIFICATION => {}
            _ => log::debug!("GL::UNKNOWN {{ src: {source}, ty: {ty}, id: {id} }} {msg}"),
        });
    }

    Ok((sdl, video, View::new(window), ev, ep, gl_context, gl))
}
