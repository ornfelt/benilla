//! The window's title names the backends and the frame rate, the way the `my_wow/c/wow` client
//! does: "benilla - win32 gl4" from the first frame, then "benilla - win32 gl4 - 144fps" once a
//! second. The names are the ones `WOW_GFX_WINDOW` / `WOW_GFX_DEVICE` take. The title goes to the
//! gfx window directly, not through `Window::title`, so the change once a second does not trip
//! `Changed<Window>` (which, among others, reconfigures the loading screen's surface).

use std::ffi::CString;
use std::time::{Duration, Instant};

use bevy::prelude::*;
use bevy::window::PrimaryWindow;

use crate::context::GfxContext;
use crate::ffi;

/// How often the frame rate in the title is refreshed.
const TITLE_PERIOD: Duration = Duration::from_secs(1);

pub(crate) fn build(app: &mut App) {
    app.add_systems(Last, update_title);
}

/// The frames counted since the title was last set.
#[derive(Default)]
struct FrameCount {
    since: Option<Instant>,
    frames: u32,
}

/// "<base> - <window> <device>", with " - <fps>fps" when there is a rate to show.
fn format_title(base: &str, window: &str, device: &str, fps: Option<u32>) -> String {
    match fps {
        Some(fps) => format!("{base} - {window} {device} - {fps}fps"),
        None => format!("{base} - {window} {device}"),
    }
}

/// Nothing without a context or a primary window (a headless app).
fn update_title(
    ctx: Option<NonSend<GfxContext>>,
    windows: Query<&Window, With<PrimaryWindow>>,
    mut count: Local<FrameCount>,
) {
    let Some(ctx) = ctx else {
        return;
    };
    let Ok(window) = windows.single() else {
        return;
    };
    let now = Instant::now();
    let fps = match count.since {
        // The first frame: the backends at once, the rate a second later.
        None => None,
        Some(since) => {
            count.frames += 1;
            let elapsed = now - since;
            if elapsed < TITLE_PERIOD {
                return;
            }
            let fps = (f64::from(count.frames) / elapsed.as_secs_f64()).round() as u32;
            count.frames = 0;
            Some(fps)
        }
    };
    count.since = Some(now);
    let backends = ctx.backends;
    let title = format_title(
        &window.title,
        backends.window_name(),
        backends.device_name(),
        fps,
    );
    let title = CString::new(title.replace('\0', "")).unwrap_or_default();
    // SAFETY: the live window and a NUL-terminated title, copied by the call.
    unsafe { ffi::gfx_dll_window_set_title(ctx.window, title.as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_names_the_backends_then_the_rate() {
        assert_eq!(format_title("benilla", "win32", "gl4", None), "benilla - win32 gl4");
        assert_eq!(
            format_title("benilla", "sdl", "vk", Some(144)),
            "benilla - sdl vk - 144fps"
        );
    }
}
