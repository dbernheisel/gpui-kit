//! DirectComposition adapter for GPUI Fast's window composition on Windows.
//!
//! WebView2 draws into the native surface's visual through a composition controller (Wry's
//! `with_composition_root_visual`), between GPUI's base content and its overlays, so GPUI
//! overlays draw above the page. A composition controller has no window to take the mouse, so
//! GPUI hands the surface the pointer input its hit test gives it (overlays above the page keep
//! theirs), and this forwards it with `SendMouseInput`. The keyboard needs no forwarding: a
//! press in the page moves focus into it, and WebView2's own input window receives the keys. The page's cursor is reported
//! through [`NativeWebViewSurface::cursor_style`] for the hosting element to apply while it
//! paints, since GPUI picks the window's cursor each frame.
use std::{
    any::Any,
    cell::Cell,
    rc::{Rc, Weak},
};

use ::windows::Win32::{
    Foundation::POINT,
    Graphics::DirectComposition::IDCompositionVisual,
    UI::WindowsAndMessaging::{
        HCURSOR, SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursor, SystemParametersInfoW, WHEEL_DELTA,
    },
};
use ::windows::core::Interface as _;
use anyhow::{Context as _, Result};
use gpui::{
    AnyWindowHandle, AsyncApp, Bounds, CursorStyle, DispatchEventResult, Modifiers, MouseButton,
    NavigationDirection, Pixels, PlatformInput, ScrollDelta, Task, Window,
    WindowCompositionSurface,
};
use webview2_com::{
    CursorChangedEventHandler, Microsoft::Web::WebView2::Win32::*, TrySuspendCompletedHandler,
};
use wry::WebViewExtWindows as _;

/// What the input handler and the cursor callback share with the surface.
struct Shared {
    controller: ICoreWebView2CompositionController,
    /// The page's window-relative bounds and the window's scale, as last placed.
    document: Cell<(Bounds<Pixels>, f32)>,
    /// The page's cursor while the pointer is over it.
    cursor: Cell<Option<CursorStyle>>,
    /// Asks for the window to be drawn again, so the hosting element applies a changed cursor.
    cursor_changed: async_channel::Sender<()>,
    hovered: Cell<bool>,
    /// Whether the element shows the page, and whether its window can be seen: WebView2 in a
    /// visual can't see the window minimized, so the page is visible to it only while both hold.
    shown: Cell<bool>,
    window_visible: Cell<bool>,
}

impl Shared {
    /// Tells WebView2 whether the page can be seen, which stops its rendering while it can't,
    /// and then suspends the page's process, its timers with it, until it shows again.
    fn update_visibility(&self) -> Result<()> {
        let visible = self.shown.get() && self.window_visible.get();
        let controller = self.controller.cast::<ICoreWebView2Controller>()?;
        // SAFETY: the page's controller, on its UI thread.
        unsafe {
            controller.SetIsVisible(visible)?;
            if !visible {
                controller
                    .CoreWebView2()?
                    .cast::<ICoreWebView2_3>()?
                    .TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))))?;
            }
        }
        Ok(())
    }
}

/// The page's visual, inside a surface's that clips it. WebView2 draws at its visual's origin
/// whatever the controller's bounds say, so a page partly scrolled out of view keeps its place
/// only when its visual sits at the whole document inside a parent that shows what's visible.
/// GPUI Fast's own nesting can't hold it: it adds every surface to its parent again on each
/// change of geometry, which DirectComposition refuses for a native parent's child. So `page`
/// is taken out of GPUI's tree and its visual added to `clip`'s once, here: GPUI places,
/// shows and hit-tests `clip`, and leaves a native visual's children alone.
pub(super) struct Surfaces {
    clip: WindowCompositionSurface,
    page: WindowCompositionSurface,
}

pub(super) struct NativeWebViewSurface {
    clip: WindowCompositionSurface,
    page: WindowCompositionSurface,
    shared: Rc<Shared>,
    window: AnyWindowHandle,
    cx: AsyncApp,
    _cursor: Task<()>,
    _window_visibility: gpui::Subscription,
}

impl NativeWebViewSurface {
    /// Creates the native surfaces and returns them with the visual Wry builds the page into.
    pub(super) fn create(window: &mut Window) -> Result<(Surfaces, ::windows::core::IUnknown)> {
        let composition = window.enable_window_composition()?;
        let clip = composition.create_native_surface()?;
        let nest = || {
            let page = composition.create_native_surface()?;
            composition.remove_surface(page.id())?;
            // Removing it hid it; the clip shows and hides it from now on.
            page.platform_surface()?.set_visible(true)?;
            let nested = visual(&page)?;
            // SAFETY: both visuals are on the window's device, on its UI thread; GPUI's order
            // took the page's out of the root just now.
            unsafe { visual(&clip)?.AddVisual(&nested, true, None) }?;
            anyhow::Ok((page, nested.cast()?))
        };
        match nest() {
            Ok((page, visual)) => Ok((Surfaces { clip, page }, visual)),
            Err(error) => {
                composition.remove_surface(clip.id())?;
                Err(error)
            }
        }
    }

    /// Takes the page Wry built into `surface`'s visual: forwards the surface's pointer input
    /// to it, follows its cursor, and moves it to a new visual when the compositor is recreated.
    pub(super) fn attach(
        Surfaces { clip, page }: Surfaces,
        webview: &wry::WebView,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Result<Self> {
        let controller = webview
            .composition_controller()
            .context("WebView2 was not built in the composition surface")?;
        // WebView2 reports a new cursor from its own callback, and GPUI's input a page left
        // outside any GPUI update; a task draws the window again for the hosting element to
        // apply the cursor, or stop applying it.
        let (cursor_changed, changes) = async_channel::unbounded::<()>();
        let shared = Rc::new(Shared {
            controller: controller.clone(),
            document: Cell::new((Bounds::default(), window.scale_factor())),
            cursor: Cell::new(None),
            cursor_changed,
            hovered: Cell::new(false),
            shown: Cell::new(true),
            window_visible: Cell::new(window.is_visible()),
        });
        shared.update_visibility()?;
        let weak = Rc::downgrade(&shared);
        let _window_visibility = window.observe_window_visibility(move |visibility, _, _| {
            if let Some(shared) = weak.upgrade() {
                shared.window_visible.set(visibility.is_visible());
                if let Err(error) = shared.update_visibility() {
                    log::warn!("cannot show or hide WebView2 with its window: {error:#}");
                }
            }
        });
        let composition = window.enable_window_composition()?;
        let weak = Rc::downgrade(&shared);
        composition.on_input(clip.id(), move |input| receive(&weak, input))?;

        // A recreated compositor gives each surface a new visual, the page's before the clip's
        // callback runs: nest the new page visual again and draw the page into it.
        let callback_controller = controller.clone();
        let callback_page = page.clone();
        clip.platform_surface()?
            .set_compositor_recreated_callback(Rc::new(move |handle: Box<dyn Any>| {
                let clip = downcast_visual(handle)?;
                let page = visual(&callback_page)?;
                // SAFETY: both visuals are on the window's recreated device, on the UI thread.
                unsafe {
                    clip.AddVisual(&page, true, None)?;
                    callback_controller.SetRootVisualTarget(&page)?;
                }
                Ok(())
            }))?;

        let weak = Rc::downgrade(&shared);
        let mut token = 0i64;
        // SAFETY: the handler runs on this UI thread and holds the shared state weakly.
        unsafe {
            controller.add_CursorChanged(
                &CursorChangedEventHandler::create(Box::new(move |sender, _| {
                    if let (Some(shared), Some(sender)) = (weak.upgrade(), sender) {
                        let mut id = 0u32;
                        sender.SystemCursorId(&mut id)?;
                        let cursor = cursor_style(id);
                        if shared.hovered.get()
                            && shared.cursor.replace(Some(cursor)) != Some(cursor)
                        {
                            // GPUI applies a window's cursor at the next WM_SETCURSOR, which
                            // only a mouse move sends, and this event comes after the move that
                            // caused it: set it now, as WebView2 asks of visual hosts, and let
                            // the refresh give GPUI the same cursor for the moves after.
                            let mut handle = HCURSOR::default();
                            sender.Cursor(&mut handle)?;
                            SetCursor(Some(handle));
                            let _ = shared.cursor_changed.try_send(());
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        let _cursor = window.spawn(cx, async move |cx| {
            while changes.recv().await.is_ok() {
                if cx.update(|window, _| window.refresh()).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            clip,
            page,
            shared,
            window: window.window_handle(),
            cx: cx.to_async(),
            _cursor,
            _window_visibility,
        })
    }

    pub(super) fn set_scale_factor(&self, scale_factor: f32) {
        let (document, _) = self.shared.document.get();
        self.shared.document.set((document, scale_factor));
    }

    /// The page's visual takes the whole `document`, so its DOM viewport stays the document,
    /// and its parent shows only `visible` of it.
    pub(super) fn set_geometry(
        &self,
        webview: &wry::WebView,
        document: Bounds<Pixels>,
        visible: Bounds<Pixels>,
    ) -> Result<()> {
        let (_, scale) = self.shared.document.get();
        let visible = visible.to_device_pixels(scale);
        self.clip.platform_surface()?.set_bounds(visible)?;
        // Out of GPUI's tree, the page's surface is placed relative to the clip's by hand; each
        // call commits the device's changes.
        let page = self.page.platform_surface()?;
        page.set_parent_origin(visible.origin)?;
        page.set_bounds(document.to_device_pixels(scale))?;
        let device = |pixels: Pixels| (f32::from(pixels) * scale).round() as i32;
        // SAFETY: Wry's controller, on its UI thread. Its position doesn't move what it draws
        // in a visual, only its size counts.
        unsafe {
            webview
                .controller()
                .SetBounds(::windows::Win32::Foundation::RECT {
                    left: 0,
                    top: 0,
                    right: device(document.size.width),
                    bottom: device(document.size.height),
                })?;
        }
        self.shared.document.set((document, scale));
        Ok(())
    }

    /// Window-relative bounds, which Wry's caller gives in physical pixels.
    pub(super) fn set_bounds(&self, webview: &wry::WebView, rect: wry::Rect) -> Result<()> {
        let (_, scale) = self.shared.document.get();
        let position = rect.position.to_logical::<f32>(f64::from(scale));
        let size = rect.size.to_logical::<f32>(f64::from(scale));
        let bounds = Bounds::new(
            gpui::point(gpui::px(position.x), gpui::px(position.y)),
            gpui::size(gpui::px(size.width), gpui::px(size.height)),
        );
        self.set_geometry(webview, bounds, bounds)
    }

    pub(super) fn set_visible(&self, visible: bool) -> Result<()> {
        if !visible {
            self.shared.hovered.set(false);
            self.shared.cursor.set(None);
        }
        // Wry has just set WebView2's visibility to the element's alone.
        self.shared.shown.set(visible);
        self.shared.update_visibility()?;
        self.clip.platform_surface()?.set_visible(visible)
    }

    /// The page's cursor while the pointer is over it.
    pub(super) fn cursor_style(&self) -> Option<CursorStyle> {
        self.shared.cursor.get()
    }

    pub(super) fn release(self, webview: Rc<wry::WebView>) {
        // Entity destruction can occur while App is borrowed. Close the page, then remove its
        // visual, on the foreground executor.
        let Self {
            clip,
            page,
            window,
            cx,
            ..
        } = self;
        cx.spawn(async move |cx| {
            drop(webview);
            let result = window.update(cx, |_, window, _| {
                window
                    .enable_window_composition()?
                    .remove_surface(clip.id())?;
                drop(page);
                window.refresh();
                anyhow::Ok(())
            });
            if let Ok(Err(error)) = result {
                log::warn!("cannot release WebView composition surface: {error:#}");
            }
        })
        .detach();
    }
}

/// A native surface's DirectComposition visual.
fn visual(surface: &WindowCompositionSurface) -> Result<IDCompositionVisual> {
    downcast_visual(surface.platform_surface()?.platform_handle()?)
}

fn downcast_visual(handle: Box<dyn Any>) -> Result<IDCompositionVisual> {
    let unknown = handle
        .downcast::<::windows::core::IUnknown>()
        .map_err(|_| anyhow::anyhow!("native surface is not a DirectComposition visual"))?;
    Ok(unknown.cast()?)
}

/// Forwards one pointer event GPUI gave the surface to the page.
fn receive(shared: &Weak<Shared>, input: &PlatformInput) -> DispatchEventResult {
    let consumed = DispatchEventResult {
        propagate: false,
        default_prevented: false,
    };
    let Some(shared) = shared.upgrade() else {
        return DispatchEventResult {
            propagate: true,
            default_prevented: false,
        };
    };
    let send = |kind, button, modifiers: &Modifiers, data: u32, position: gpui::Point<Pixels>| {
        let (document, scale) = shared.document.get();
        let point = POINT {
            x: (f32::from(position.x - document.origin.x) * scale).round() as i32,
            y: (f32::from(position.y - document.origin.y) * scale).round() as i32,
        };
        // SAFETY: the page's controller, on the UI thread that dispatches GPUI's input.
        if let Err(error) = unsafe {
            shared
                .controller
                .SendMouseInput(kind, virtual_keys(button, modifiers), data, point)
        } {
            log::warn!("cannot send mouse input to WebView2: {error}");
        }
    };
    match input {
        PlatformInput::MouseDown(event) => {
            // A press in the page takes the keyboard, as a click in a windowed WebView2 does;
            // the press itself then focuses what it lands on.
            // SAFETY: the page's controller, on the UI thread.
            if let Err(error) = unsafe {
                shared
                    .controller
                    .cast::<ICoreWebView2Controller>()
                    .and_then(|controller| {
                        controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
                    })
            } {
                log::warn!("cannot focus WebView2: {error}");
            }
            // The page's second click is a double click, as Windows sends it.
            let double = event.click_count > 1 && event.click_count % 2 == 0;
            send(
                button_kind(event.button, Press::Down { double }),
                Some(event.button),
                &event.modifiers,
                x_button(event.button),
                event.position,
            );
        }
        PlatformInput::MouseUp(event) => send(
            button_kind(event.button, Press::Up),
            None,
            &event.modifiers,
            x_button(event.button),
            event.position,
        ),
        PlatformInput::MouseMove(event) => {
            shared.hovered.set(true);
            send(
                COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE,
                event.pressed_button,
                &event.modifiers,
                0,
                event.position,
            );
        }
        PlatformInput::MouseExited(_) => {
            shared.hovered.set(false);
            // The last frame set the page's cursor for the whole window: draw it again without.
            if shared.cursor.take().is_some() {
                let _ = shared.cursor_changed.try_send(());
            }
            // WebView2 takes a leave only with no keys, data or point, as WM_MOUSELEAVE has.
            // SAFETY: the page's controller, on the UI thread that dispatches GPUI's input.
            if let Err(error) = unsafe {
                shared.controller.SendMouseInput(
                    COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE,
                    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
                    0,
                    POINT::default(),
                )
            } {
                log::warn!("cannot send mouse input to WebView2: {error}");
            }
        }
        PlatformInput::Scroll(event) => {
            for (kind, notches) in wheel_notches(event.delta, event.modifiers.shift) {
                send(
                    kind,
                    None,
                    &event.modifiers,
                    (notches * WHEEL_DELTA as f32).round() as i32 as u32,
                    event.position,
                );
            }
        }
        _ => {
            return DispatchEventResult {
                propagate: true,
                default_prevented: false,
            };
        }
    }
    consumed
}

enum Press {
    Down { double: bool },
    Up,
}

fn button_kind(button: MouseButton, press: Press) -> COREWEBVIEW2_MOUSE_EVENT_KIND {
    match (button, press) {
        (MouseButton::Left, Press::Down { double: false }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN
        }
        (MouseButton::Left, Press::Down { double: true }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK
        }
        (MouseButton::Left, Press::Up) => COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
        (MouseButton::Right, Press::Down { double: false }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN
        }
        (MouseButton::Right, Press::Down { double: true }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK
        }
        (MouseButton::Right, Press::Up) => COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP,
        (MouseButton::Middle, Press::Down { double: false }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN
        }
        (MouseButton::Middle, Press::Down { double: true }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK
        }
        (MouseButton::Middle, Press::Up) => COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP,
        (MouseButton::Navigate(_), Press::Down { double: false }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOWN
        }
        (MouseButton::Navigate(_), Press::Down { double: true }) => {
            COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOUBLE_CLICK
        }
        (MouseButton::Navigate(_), Press::Up) => COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_UP,
    }
}

/// The mouse data of an X button's press: which one.
fn x_button(button: MouseButton) -> u32 {
    match button {
        MouseButton::Navigate(NavigationDirection::Back) => 1,
        MouseButton::Navigate(NavigationDirection::Forward) => 2,
        _ => 0,
    }
}

fn virtual_keys(
    button: Option<MouseButton>,
    modifiers: &Modifiers,
) -> COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS {
    let mut keys = COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE;
    if modifiers.control {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL;
    }
    if modifiers.shift {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT;
    }
    keys |= match button {
        None => COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
        Some(MouseButton::Left) => COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON,
        Some(MouseButton::Right) => COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON,
        Some(MouseButton::Middle) => COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON,
        Some(MouseButton::Navigate(NavigationDirection::Back)) => {
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1
        }
        Some(MouseButton::Navigate(NavigationDirection::Forward)) => {
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2
        }
    };
    keys
}

/// A scroll as wheel notches, vertical then horizontal. GPUI's lines are the notches times the
/// system's lines (or, with Shift, characters) per notch; pixels, from a touchpad, count a notch
/// as Chromium scrolls one, 100 pixels.
fn wheel_notches(
    delta: ScrollDelta,
    shift: bool,
) -> impl Iterator<Item = (COREWEBVIEW2_MOUSE_EVENT_KIND, f32)> {
    let notches = match delta {
        ScrollDelta::Lines(lines) => {
            let per_notch = wheel_setting(if shift {
                SPI_GETWHEELSCROLLCHARS
            } else {
                SPI_GETWHEELSCROLLLINES
            });
            lines.map(|lines| lines / per_notch)
        }
        // GPUI Fast's page steps, for a wheel set to "One screen at a time", are whole notches.
        ScrollDelta::Pages(notches) => notches,
        ScrollDelta::Pixels(pixels) => pixels.map(|pixels| f32::from(pixels) / 100.),
    };
    // WebView2's horizontal wheel turns right for a positive amount, GPUI's delta left.
    [
        (COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, notches.y),
        (COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL, -notches.x),
    ]
    .into_iter()
    .filter(|(_, notches)| *notches != 0.)
}

/// A wheel setting's lines or characters per notch: 3 when Windows doesn't say, or says 0 or
/// "a page" (`WHEEL_PAGESCROLL`).
fn wheel_setting(
    action: ::windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_ACTION,
) -> f32 {
    let mut value = 0u32;
    // SAFETY: the action writes one u32 to `value`.
    let read = unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some(&mut value as *mut u32 as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    match (read, value) {
        (Ok(()), 1..=100) => value as f32,
        _ => 3.,
    }
}

/// GPUI's cursor for a WebView2 system cursor id (`IDC_*`).
fn cursor_style(id: u32) -> CursorStyle {
    match id {
        32513 => CursorStyle::IBeam,                 // IDC_IBEAM
        32515 => CursorStyle::Crosshair,             // IDC_CROSS
        32649 => CursorStyle::PointingHand,          // IDC_HAND
        32644 => CursorStyle::ResizeLeftRight,       // IDC_SIZEWE
        32645 => CursorStyle::ResizeUpDown,          // IDC_SIZENS
        32642 => CursorStyle::ResizeUpLeftDownRight, // IDC_SIZENWSE
        32643 => CursorStyle::ResizeUpRightDownLeft, // IDC_SIZENESW
        32648 => CursorStyle::OperationNotAllowed,   // IDC_NO
        _ => CursorStyle::Arrow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    #[test]
    fn a_double_click_is_the_second_press() {
        assert_eq!(
            button_kind(MouseButton::Left, Press::Down { double: true }),
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK
        );
        assert_eq!(
            button_kind(MouseButton::Left, Press::Up),
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP
        );
    }

    #[test]
    fn touchpad_pixels_scroll_as_chromium_counts_a_notch() {
        let notches: Vec<_> =
            wheel_notches(ScrollDelta::Pixels(point(px(-50.), px(200.))), false).collect();
        assert_eq!(
            notches,
            [
                (COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, 2.),
                (COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL, 0.5),
            ]
        );
    }

    #[test]
    fn a_page_step_is_one_notch() {
        let notches: Vec<_> = wheel_notches(ScrollDelta::Pages(point(0., -1.)), false).collect();
        assert_eq!(notches, [(COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, -1.)]);
    }

    #[test]
    fn a_held_button_and_modifiers_are_virtual_keys() {
        let modifiers = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            virtual_keys(Some(MouseButton::Left), &modifiers),
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL
                | COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON
        );
    }
}
