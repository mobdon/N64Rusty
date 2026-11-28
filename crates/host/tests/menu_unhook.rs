//! Dropping the menu bar takes its window hook off the window (Windows only).
//!
//! muda 0.17's own drop leaves its subclass on the window, pointing at the
//! freed menu. While a window has any subclass, comctl32 swaps the window's
//! procedure for its own; removing the last one puts the original back. So a
//! window whose procedure is its own again carries no hook, and the test can
//! see that without sending a message to muda's (possibly dangling) hook.
#![cfg(windows)]

use n64rusty_host::config::WindowConfig;
use n64rusty_host::menu::Menu;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_WNDPROC};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

/// The window's procedure: before the menu, with it, and after its drop.
#[derive(Default)]
struct Procs(Option<[isize; 3]>);

fn window_proc(window: &Window) -> isize {
    let RawWindowHandle::Win32(h) = window.window_handle().unwrap().as_raw() else {
        panic!("not a Win32 window");
    };
    // SAFETY: the window is alive; reading its procedure changes nothing.
    unsafe { GetWindowLongPtrW(h.hwnd.get() as _, GWLP_WNDPROC) }
}

impl ApplicationHandler for Procs {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.0.is_some() {
            return;
        }
        let attrs = Window::default_attributes().with_visible(false);
        let window = event_loop.create_window(attrs).unwrap();
        let before = window_proc(&window);
        let menu = Menu::new(&window, &WindowConfig::default(), false).expect("menu bar");
        let with = window_proc(&window);
        drop(menu);
        self.0 = Some([before, with, window_proc(&window)]);
        event_loop.exit();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

#[test]
fn dropping_the_menu_unhooks_the_window() {
    // A test thread is not the main one; the hook must be set and read on
    // the window's own thread, which this event loop's is.
    let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
    let mut procs = Procs::default();
    event_loop.run_app(&mut procs).unwrap();
    let [before, with, after] = procs.0.expect("the window was made");
    assert_ne!(with, before, "the menu bar hooks the window");
    assert_eq!(
        after, before,
        "the hook is still on the window after the drop"
    );
}
