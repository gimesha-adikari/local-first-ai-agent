use std::{mem::MaybeUninit, ptr, slice};

use gdkx11::{X11Display, X11Screen, X11Window};
use gtk::{gdk, glib::translate::ToGlibPtr, prelude::*};
use x11::xlib;

pub(super) fn supports_pin(window: &gtk::ApplicationWindow) -> bool {
    GtkWindowExt::screen(window)
        .and_then(|screen| screen.downcast::<X11Screen>().ok())
        .is_some_and(|screen| {
            screen.supports_net_wm_hint(&gdk::Atom::intern("_NET_WM_STATE_ABOVE"))
        })
}

pub(super) fn uncovered(window: &gtk::ApplicationWindow) -> bool {
    let Some(surface) = window.window().filter(gdk::Window::is_viewable) else {
        return false;
    };
    let (valid, x, y) = surface.origin();
    let display = surface.display();
    let Some(monitor) = display.monitor_at_window(&surface) else {
        return false;
    };
    let bounds = monitor.geometry();
    let width = surface.width();
    let height = surface.height();
    if valid == 0
        || x < bounds.x()
        || y < bounds.y()
        || x + width > bounds.x() + bounds.width()
        || y + height > bounds.y() + bounds.height()
    {
        return false;
    }

    // Redirected windows can remain X11 "unobscured" even when the
    // compositor draws a different window over them.
    if !GtkWindowExt::screen(window).is_some_and(|screen| screen.is_composited()) {
        return true;
    }
    let scale = surface.scale_factor();
    let (Ok(display), Ok(surface)) = (
        display.downcast::<X11Display>(),
        surface.downcast::<X11Window>(),
    ) else {
        return false;
    };
    display.error_trap_push();
    // GDK owns this display and surface. This check runs on the GTK thread.
    let connection = unsafe { gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0) };
    let visible = !connection.is_null()
        && stacking_clear(connection, surface.xid(), width * scale, height * scale);
    display.error_trap_pop() == 0 && visible
}

fn stacking_clear(
    display: *mut xlib::Display,
    client: xlib::Window,
    width: i32,
    height: i32,
) -> bool {
    let mut frame = client;
    // Find the root's child that contains the client, including its WM frame.
    let root = loop {
        let Some((root, parent, _)) = tree(display, frame) else {
            return false;
        };
        if parent == root {
            break root;
        }
        if parent == 0 {
            return false;
        }
        frame = parent;
    };

    let (mut x, mut y, mut child) = (0, 0, 0);
    // The root and client came from the same live display. All outputs are writable.
    if unsafe {
        xlib::XTranslateCoordinates(display, client, root, 0, 0, &mut x, &mut y, &mut child)
    } == 0
    {
        return false;
    }
    let caption = gdk::Rectangle::new(x, y, width, height);
    let Some((_, _, windows)) = tree(display, root) else {
        return false;
    };
    // XQueryTree lists children from lowest to highest.
    let Some(position) = windows.iter().position(|window| *window == frame) else {
        return false;
    };
    windows[position + 1..].iter().all(|window| {
        let mut attrs = MaybeUninit::<xlib::XWindowAttributes>::uninit();
        // Xlib initializes the attributes on success. A vanished window fails this check.
        if unsafe { xlib::XGetWindowAttributes(display, *window, attrs.as_mut_ptr()) } == 0 {
            return false;
        }
        let attrs = unsafe { attrs.assume_init() };
        let border = attrs.border_width;
        attrs.class == xlib::InputOnly
            || attrs.map_state != xlib::IsViewable
            || caption
                .intersect(&gdk::Rectangle::new(
                    attrs.x,
                    attrs.y,
                    attrs.width + 2 * border,
                    attrs.height + 2 * border,
                ))
                .is_none()
    })
}

fn tree(
    display: *mut xlib::Display,
    window: xlib::Window,
) -> Option<(xlib::Window, xlib::Window, Vec<xlib::Window>)> {
    let (mut root, mut parent, mut len) = (0, 0, 0);
    let mut children = ptr::null_mut();
    // Xlib allocates the child list on success and transfers ownership to this call.
    let ok = unsafe {
        xlib::XQueryTree(
            display,
            window,
            &mut root,
            &mut parent,
            &mut children,
            &mut len,
        )
    };
    let list = if children.is_null() {
        Vec::new()
    } else {
        let list = unsafe { slice::from_raw_parts(children, len as usize).to_vec() };
        unsafe { xlib::XFree(children.cast()) };
        list
    };
    (ok != 0).then_some((root, parent, list))
}
