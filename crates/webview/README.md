# GPUI WebView

A webview supports for GPUI, based on [Wry](https://github.com/tauri-apps/wry).

This crate was previously published as `gpui-wry`. Replace the dependency with `gpui-webview` and `gpui_wry::` paths with `gpui_webview::`.

This still a experimental with limited features, please file issues for any bugs or missing features.

Supported platforms:

| Platform | Engine | GPUI overlays above the page |
| --- | --- | --- |
| macOS | WKWebView | With `gpui-fast` |
| Windows | WebView2 | With `gpui-fast`, on a Wry with `with_composition_root_visual` |
| Linux (X11 / XWayland) | WebKitGTK | With `gpui-fast` |
| Linux (Wayland) | — | Not supported; run on XWayland |

To render GPUI overlays above the page, run the application on GPUI Fast and enable the `gpui-fast` feature of both crates:

```toml
[dependencies]
gpui-kit = { version = "0.12", features = ["gpui-fast"] }
gpui-webview = { version = "0.12", features = ["gpui-fast"] }
```

- `gpui-kit` selects the GPUI backend, and this crate's `gpui-fast` feature follows it. The two must agree: enabling only one of them fails to compile, with an error that names the feature to enable.
- On gpui-pre, the native view is attached to the window directly. It covers GPUI content in its bounds, including popovers, dialogs, menus and tooltips. It cannot be clipped either: when its container clips it only partly, for example in a scrolled region, it keeps its full bounds and extends past the container. It is hidden only when it is scrolled out of view entirely or hidden by the application.
- With `gpui-fast` on macOS, `WebView::new()` registers the native view with window composition so GPUI overlays can render above it. Composition failures are logged and fall back to the plain native attachment.
- With `gpui-fast` on Linux, `WebView::build()` builds the native view in a window composition surface, with the same fallback.
- With `gpui-fast` on Windows, `WebView::build()` hosts WebView2 through its composition controller in a visual nested inside a window composition surface, which clips it, with the same fallback to a child window. Wry 0.57.3 can't do this; patch `wry` to a build whose `WebViewBuilderExtWindows` has `with_composition_root_visual` (this repository's `[patch.crates-io]` names one). GPUI forwards the pointer input that reaches the page to WebView2, focuses the page on a click, and takes the page's cursor through `WebView::cursor_style()`. While the page is hidden or its window minimized, WebView2 is told it can't be seen and the page is suspended; WebView2's own processes still wake.
- Use `WebView::set_bounds()` and `WebView::set_visible()` to keep the managed container and Wry child synchronized. Raw Wry handles bypass this coordination.
- Use `WebView::build()` to attach a webview to a GPUI window with the platform setup Wry needs.
- On Linux, the webview uses WebKitGTK and requires the application to run on X11 (or XWayland in a Wayland session). Start it with `gpui_kit::platform::linux(WindowingModes::X11)`; `WebView::build()` returns an error on a Wayland window. Wayland is not supported.
- On Linux, `WebView::build()` also drives GTK's main loop from GPUI. It waits on GLib's own file descriptors and timers rather than polling, and only while a web view shows in a visible window. With none showing (hidden, released, or in a minimized window), it stops once WebKit has finished hiding or releasing the view, within 2 seconds, and GTK's events wait, so a page loading out of sight continues once a web view shows again. Calls through `WebView` and `WebViewHandle` wake the loop at once; GTK calls made outside them are dispatched at its next wakeup.

Without `gpui-fast`, use the webview in a separate window or a Popup layer when overlapping GPUI content is required.

## Run Example

In the root of the repository, run:

```
cargo run -p webview
```

## License

Apache-2.0
