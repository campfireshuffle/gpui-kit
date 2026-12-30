//! AppKit calls that do not depend on window composition.

use std::{cell::Cell, ptr::NonNull, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use block2::RcBlock;
use gpui::{
    App, FocusHandle, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput,
    RenderImage, Window, point, px,
};
use objc2::{MainThreadMarker, rc::Retained, runtime::AnyObject, runtime::Sel};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSView, NSWindowOrderingMode,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSError, NSObjectProtocol as _, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKSnapshotConfiguration;
use wry::WebViewExtMacOS as _;

/// Attach the page to the window's frame view, directly above the content view.
///
/// Assistive technology is told only of GPUI's own elements inside the content view, so a page
/// in there is missing from the accessibility tree. The window's title bar stays above the page.
pub(crate) fn attach_above_content(webview: &wry::WebView) {
    let page = webview.webview();
    let Some(content) = page.window().and_then(|window| window.contentView()) else {
        return;
    };
    // SAFETY: runs on the main thread; the window owns both views.
    if let Some(frame) = unsafe { content.superview() } {
        frame.addSubview_positioned_relativeTo(&page, NSWindowOrderingMode::Above, Some(&content));
    }
}

/// Let a pinch magnify the page.
pub(crate) fn allow_magnification(webview: &wry::WebView) {
    // SAFETY: runs on the main thread, where the page was made.
    unsafe { webview.webview().setAllowsMagnification(true) };
}

/// Place the page at bounds relative to the window's content view, whichever view it is in.
pub(crate) fn set_bounds(webview: &wry::WebView, bounds: wry::Rect) {
    let page = webview.webview();
    let Some(window) = page.window() else { return };
    let Some(content) = window.contentView() else {
        return;
    };
    let scale = window.backingScaleFactor();
    let position = bounds.position.to_logical::<f64>(scale);
    let size = bounds.size.to_logical::<f64>(scale);
    let y = if content.isFlipped() {
        position.y
    } else {
        content.bounds().size.height - position.y - size.height
    };
    let rect = NSRect::new(
        NSPoint::new(position.x, y),
        NSSize::new(size.width, size.height),
    );
    // SAFETY: runs on the main thread; both views are in the same window.
    let parent = unsafe { page.superview() };
    page.setFrame(content.convertRect_toView(rect, parent.as_deref()));
}

/// Watches clicks on the page, which AppKit sends straight to WebKit and never to GPUI.
/// Dropping the value stops watching.
pub(crate) struct PageClicks {
    monitor: Retained<AnyObject>,
}

impl Drop for PageClicks {
    fn drop(&mut self) {
        // SAFETY: `monitor` was returned by `addLocalMonitorForEventsMatchingMask:handler:`.
        unsafe { NSEvent::removeMonitor(&self.monitor) };
    }
}

/// Move GPUI focus to the page when it is clicked, as `linux::forward_mouse_down` does on
/// Linux.
///
/// With `forward_input`, the clicks are also dispatched to GPUI: each press on the page, and
/// its release when it comes, wherever the pointer is then. Leave it off when GPUI Fast's
/// window composition hosts the page, because composition already dispatches the presses and
/// releases over native views to GPUI.
pub(crate) fn forward_mouse_down(
    webview: &wry::WebView,
    focus_handle: FocusHandle,
    forward_input: bool,
    window: &Window,
    cx: &App,
) -> Option<PageClicks> {
    let page = webview.webview();
    let handle = window.window_handle();
    let cx = cx.to_async();
    // The buttons pressed on the page whose release GPUI has not received yet.
    let pressed = Cell::new(0u64);
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: AppKit passes a valid event and runs local monitors on the main thread.
        let ns_event = unsafe { event.as_ref() };
        if let Some((input, focus)) = page_input(&page, ns_event, forward_input, &pressed) {
            let focus_handle = focus.then(|| focus_handle.clone());
            // The monitor runs inside AppKit's event dispatch; update GPUI once it is done.
            cx.spawn(async move |cx| {
                handle.update(cx, |_, window, cx| {
                    if let Some(input) = input {
                        window.dispatch_event(input, cx);
                    }
                    // The page has the keyboard now. GPUI focus follows it, so the window's
                    // edit commands reach the page, and moving GPUI focus elsewhere later
                    // gives the keyboard back to the GPUI view.
                    if let Some(focus_handle) = focus_handle {
                        window.focus(&focus_handle, cx);
                    }
                })
            })
            .detach();
        }
        event.as_ptr()
    });
    let mask = NSEventMask::LeftMouseDown
        | NSEventMask::RightMouseDown
        | NSEventMask::OtherMouseDown
        | NSEventMask::LeftMouseUp
        | NSEventMask::RightMouseUp
        | NSEventMask::OtherMouseUp;
    // SAFETY: the handler returns the event it was given, which AppKit keeps alive.
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) }?;
    Some(PageClicks { monitor })
}

/// What a mouse event means for GPUI: the input to dispatch, if any, and whether GPUI focus
/// moves to the page. `pressed` holds the buttons pressed on the page and not yet released.
fn page_input(
    page: &NSView,
    event: &NSEvent,
    forward_input: bool,
    pressed: &Cell<u64>,
) -> Option<(Option<PlatformInput>, bool)> {
    let (button, down) = match event.r#type() {
        NSEventType::LeftMouseDown => (MouseButton::Left, true),
        NSEventType::RightMouseDown => (MouseButton::Right, true),
        NSEventType::OtherMouseDown => (MouseButton::Middle, true),
        NSEventType::LeftMouseUp => (MouseButton::Left, false),
        NSEventType::RightMouseUp => (MouseButton::Right, false),
        NSEventType::OtherMouseUp => (MouseButton::Middle, false),
        _ => return None,
    };
    let bit = 1u64.checked_shl(event.buttonNumber() as u32).unwrap_or(0);
    let mtm = MainThreadMarker::new()?;
    let window = event.window(mtm)?;
    if page.window().as_deref().map(|w| w as *const _) != Some(&*window as *const _) {
        return None;
    }
    let content = window.contentView()?;
    let location = event.locationInWindow();
    if down {
        // SAFETY: runs on the main thread; the content view's superview is the window's frame
        // view, which holds the page too. It has no superview, so it takes window coordinates.
        let frame = unsafe { content.superview() }?;
        if !frame.hitTest(location)?.isDescendantOf(page) {
            return None;
        }
        if !forward_input {
            return Some((None, true));
        }
        pressed.set(pressed.get() | bit);
    } else {
        if !forward_input || pressed.get() & bit == 0 {
            return None;
        }
        pressed.set(pressed.get() & !bit);
    }
    let local = content.convertPoint_fromView(location, None);
    let y = if content.isFlipped() {
        local.y
    } else {
        content.frame().size.height - local.y
    };
    let position = point(px(local.x as f32), px(y as f32));
    let modifiers = modifiers(event.modifierFlags());
    let click_count = event.clickCount().max(1) as usize;
    let input = if down {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        })
    } else {
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        })
    };
    Some((Some(input), down))
}

fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
    Modifiers {
        control: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        shift: flags.contains(NSEventModifierFlags::Shift),
        platform: flags.contains(NSEventModifierFlags::Command),
        function: flags.contains(NSEventModifierFlags::Function),
    }
}

/// Give the keyboard back to the GPUI view, if the page has it.
///
/// Wry's `focus_parent` makes the GPUI view the first responder unconditionally, so it would
/// also take the keyboard from another page in the same window.
pub(crate) fn release_keyboard(webview: &wry::WebView) {
    let page = webview.webview();
    let has_keyboard = page
        .window()
        .and_then(|window| window.firstResponder())
        .is_some_and(|responder| {
            responder
                .downcast_ref::<NSView>()
                .is_some_and(|view| view.isDescendantOf(&page))
        });
    if has_keyboard {
        let _ = webview.focus_parent();
    }
}

/// Run a standard AppKit edit command, such as `copy:`, on the page.
pub(crate) fn perform_edit_command(webview: &wry::WebView, command: Sel) {
    let page = webview.webview();
    if page.respondsToSelector(command) {
        // SAFETY: the page responds to `command`, an `NSResponder` edit action taking a sender.
        let _: *mut AnyObject = unsafe {
            objc2::msg_send![&*page, performSelector: command, withObject: None::<&AnyObject>]
        };
    }
}

/// Give the page an appearance of its own; `None` inherits the window's again.
pub(crate) fn set_theme(webview: &wry::WebView, theme: wry::Theme) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua,
        NSAppearanceNameDarkAqua,
    };
    use wry::WebViewExtMacOS as _;

    let name = match theme {
        wry::Theme::Dark => Some(unsafe { NSAppearanceNameDarkAqua }),
        wry::Theme::Light => Some(unsafe { NSAppearanceNameAqua }),
        _ => None,
    };
    let appearance = name.and_then(NSAppearance::appearanceNamed);
    webview.webview().setAppearance(appearance.as_deref());
}

/// Take a picture of what the page shows now.
pub(crate) fn snapshot(
    webview: &wry::WebView,
    callback: impl FnOnce(Result<Arc<RenderImage>>) + 'static,
) -> Result<()> {
    let mtm = MainThreadMarker::new().context("not on the main thread")?;
    let callback = Cell::new(Some(callback));
    let done = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        // SAFETY: WebKit passes a valid image or a valid error, or null for either.
        let (image, error) = unsafe { (image.as_ref(), error.as_ref()) };
        let picture = match (image, error) {
            (Some(image), _) => render_image(image),
            (None, Some(error)) => Err(anyhow!("{}", error.localizedDescription())),
            (None, None) => Err(anyhow!("WebKit returned no snapshot")),
        };
        if let Some(callback) = callback.take() {
            callback(picture);
        }
    });
    // SAFETY: runs on the main thread, where WebKit also calls `done`.
    unsafe {
        let configuration = WKSnapshotConfiguration::new(mtm);
        // The page is on the screen already. Waiting for its next update would only take longer.
        configuration.setAfterScreenUpdates(false);
        webview
            .webview()
            .takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &done);
    }
    Ok(())
}

fn render_image(image: &NSImage) -> Result<Arc<RenderImage>> {
    // SAFETY: a null rect asks for the image's own size.
    let image =
        unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
            .context("the snapshot has no pixels")?;
    let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    let mut pixels = vec![0u8; width * height * 4];
    // SAFETY: the name is a constant that Core Graphics exports.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
    // `RenderImage` holds premultiplied BGRA.
    let format = CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0;
    // SAFETY: `pixels` has `height` rows of `width * 4` bytes and outlives the context.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            space.as_deref(),
            format,
        )
    }
    .context("could not draw the snapshot")?;
    let bounds = CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64));
    CGContext::draw_image(Some(&context), bounds, Some(&image));
    drop(context);
    let pixels = image::RgbaImage::from_raw(width as u32, height as u32, pixels)
        .context("the snapshot has the wrong size")?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
