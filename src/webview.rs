#[cfg(windows)]
pub(crate) use win::{BrowserView, focus_host};

#[cfg(not(windows))]
pub(crate) fn focus_host(_: &gpui::Window) {}

#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct BrowserView;

#[cfg(not(windows))]
impl BrowserView {
    pub(crate) fn show(
        &mut self,
        _: &gpui::Window,
        _: &gpui::App,
        _: gpui::Bounds<gpui::Pixels>,
        _: (&str, u64),
    ) -> anyhow::Result<()> {
        anyhow::bail!("The embedded browser is available on Windows.")
    }

    pub(crate) fn hide(&mut self) {}

    pub(crate) fn current_url(&self) -> Option<String> {
        None
    }
}

#[cfg(any(windows, test))]
fn can_navigate(address: &str) -> bool {
    address == "about:blank"
        || (!address.contains('\0')
            && url::Url::parse(address)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()))
}

#[cfg(windows)]
mod win {
    use std::{cell::RefCell, os::windows::ffi::OsStrExt, rc::Rc};

    use anyhow::{Context as _, Result, ensure};
    use gpui::{App, AsyncWindowContext, Bounds, Pixels, Point, Window};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use webview2_com::{
        CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
        LaunchingExternalUriSchemeEventHandler,
        Microsoft::Web::WebView2::Win32::{
            CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
            ICoreWebView2_18, ICoreWebView2EnvironmentOptions,
        },
        MoveFocusRequestedEventHandler, NavigationStartingEventHandler,
        NewWindowRequestedEventHandler, SourceChangedEventHandler, take_pwstr,
    };
    use windows::{
        Win32::Foundation::{HWND, RECT},
        core::{Interface, PCWSTR, PWSTR},
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};

    fn hwnd(window: &Window) -> Option<HWND> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else {
            return None;
        };
        Some(HWND(handle.hwnd.get() as _))
    }

    pub(crate) fn focus_host(window: &Window) {
        if let Some(parent) = hwnd(window) {
            unsafe {
                if GetFocus() != parent.0 {
                    SetFocus(parent.0);
                }
            }
        }
    }

    #[derive(Default)]
    pub(crate) struct BrowserView {
        state: Option<Rc<RefCell<State>>>,
    }

    enum State {
        Starting,
        Ready(Controller),
        Failed(String),
    }

    struct Controller {
        controller: ICoreWebView2Controller,
        webview: ICoreWebView2,
        bounds: Option<[i32; 4]>,
        parent_origin: Option<Point<Pixels>>,
        request: Option<(String, u64)>,
        visible: bool,
    }

    impl Controller {
        fn new(controller: ICoreWebView2Controller, parent: HWND, cx: AsyncWindowContext) -> Result<Self> {
            let webview = match unsafe { controller.CoreWebView2() } {
                Ok(webview) => webview,
                Err(error) => {
                    let _ = unsafe { controller.Close() };
                    return Err(error.into());
                }
            };
            let view = Self {
                controller,
                webview,
                bounds: None,
                parent_origin: None,
                request: None,
                visible: false,
            };
            unsafe {
                view.controller.SetIsVisible(false)?;
                let settings = view.webview.Settings()?;
                settings.SetAreHostObjectsAllowed(false)?;
                settings.SetIsWebMessageEnabled(false)?;
                let mut token = 0;
                view.controller.add_MoveFocusRequested(
                    &MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
                        if let Some(args) = args {
                            SetFocus(parent.0);
                            args.SetHandled(GetFocus() == parent.0)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
                view.webview.add_NavigationStarting(
                    &NavigationStartingEventHandler::create(Box::new(|_, args| {
                        if let Some(args) = args {
                            let mut uri = PWSTR::null();
                            if args.Uri(&mut uri).is_err() || !super::can_navigate(&take_pwstr(uri)) {
                                args.SetCancel(true)?;
                            }
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
                view.webview.add_NewWindowRequested(
                    &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                        if let Some(args) = args {
                            args.SetHandled(true)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
                view.webview
                    .cast::<ICoreWebView2_18>()
                    .context("Update the Microsoft Edge WebView2 Runtime to use the browser")?
                    .add_LaunchingExternalUriScheme(
                        &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
                            if let Some(args) = args {
                                args.SetCancel(true)?;
                            }
                            Ok(())
                        })),
                        &mut token,
                    )?;
                view.webview.add_SourceChanged(
                    &SourceChangedEventHandler::create(Box::new(move |_, _| {
                        refresh(&cx);
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
            Ok(view)
        }

        fn source(&self) -> Option<String> {
            self.request.as_ref()?;
            let mut source = PWSTR::null();
            unsafe { self.webview.Source(&mut source) }.ok()?;
            let source = take_pwstr(source);
            super::can_navigate(&source).then_some(source)
        }
    }

    impl Drop for Controller {
        fn drop(&mut self) {
            let _ = unsafe { self.controller.Close() };
        }
    }

    impl BrowserView {
        fn start(&mut self, window: &Window, cx: &App) -> Result<()> {
            let parent = hwnd(window).context("WebView2 requires a Win32 window.")?;
            let profile = std::path::absolute(crate::mods::app_dir().join("webview2"))?;
            let profile: Vec<_> = profile.as_os_str().encode_wide().chain([0]).collect();
            let state = Rc::new(RefCell::new(State::Starting));
            let weak = Rc::downgrade(&state);
            let cx = window.to_async(cx);

            // GPUI initializes OLE on the UI thread and pumps the completion callbacks.
            let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
                move |status, environment| {
                    let Some(state) = weak.upgrade() else { return Ok(()) };
                    let result = (|| -> Result<()> {
                        status?;
                        let environment =
                            environment.context("WebView2 environment was unavailable")?;
                        let weak = Rc::downgrade(&state);
                        let cx = cx.clone();
                        let handler = CreateCoreWebView2ControllerCompletedHandler::create(
                            Box::new(move |status, controller| {
                                if let Some(state) = weak.upgrade() {
                                    let result = (|| {
                                        status?;
                                        Controller::new(
                                            controller.context("WebView2 controller was unavailable")?,
                                            parent,
                                            cx.clone(),
                                        )
                                    })();
                                    *state.borrow_mut() = match result {
                                        Ok(controller) => State::Ready(controller),
                                        Err(error) => State::Failed(format!("Could not initialize WebView2: {error}")),
                                    };
                                    refresh(&cx);
                                } else if let Some(controller) = controller {
                                    let _ = unsafe { controller.Close() };
                                }
                                Ok(())
                            }),
                        );
                        unsafe { environment.CreateCoreWebView2Controller(parent, &handler) }?;
                        Ok(())
                    })();
                    if let Err(error) = result {
                        *state.borrow_mut() =
                            State::Failed(format!("Could not initialize WebView2: {error}"));
                        refresh(&cx);
                    }
                    Ok(())
                },
            ));
            let result = unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    PCWSTR(profile.as_ptr()),
                    None::<&ICoreWebView2EnvironmentOptions>,
                    &handler,
                )
            }
            .context("Could not start WebView2. Check that the Microsoft Edge WebView2 Runtime is installed.");
            if let Err(error) = result {
                *state.borrow_mut() = State::Failed(format!("{error:#}"));
            }
            self.state = Some(state);
            Ok(())
        }

        pub(crate) fn show(
            &mut self,
            window: &Window,
            cx: &App,
            bounds: Bounds<Pixels>,
            request: (&str, u64),
        ) -> Result<()> {
            let scale = window.scale_factor();
            let [left, top, right, bottom] = [
                (bounds.left().as_f32() * scale).ceil() as i32,
                (bounds.top().as_f32() * scale).ceil() as i32,
                (bounds.right().as_f32() * scale).floor() as i32,
                (bounds.bottom().as_f32() * scale).floor() as i32,
            ];
            if left >= right || top >= bottom {
                self.hide();
                return Ok(());
            }
            if self.state.is_none() {
                self.start(window, cx)?;
            }
            let mut state = self.state.as_ref().unwrap().borrow_mut();
            let view = match &mut *state {
                State::Starting => return Ok(()),
                State::Ready(view) => view,
                State::Failed(error) => anyhow::bail!("{error}"),
            };

            unsafe {
                let bounds = [left, top, right, bottom];
                if view.bounds != Some(bounds) {
                    view.controller.SetBounds(RECT {
                        left,
                        top,
                        right,
                        bottom,
                    })?;
                    view.bounds = Some(bounds);
                }
                let origin = window.bounds().origin;
                if view.parent_origin != Some(origin) {
                    view.controller.NotifyParentWindowPositionChanged()?;
                    view.parent_origin = Some(origin);
                }
                if view.request.as_ref().map(|(url, serial)| (url.as_str(), *serial))
                    != Some(request)
                {
                    ensure!(super::can_navigate(request.0), "Enter an HTTP or HTTPS address.");
                    if view.source().as_deref() == Some(request.0) {
                        view.webview.Reload()?;
                    } else {
                        let url: Vec<_> = request.0.encode_utf16().chain([0]).collect();
                        view.webview.Navigate(PCWSTR(url.as_ptr()))?;
                    }
                    view.request = Some((request.0.into(), request.1));
                }
                if !view.visible {
                    view.controller.SetIsVisible(true)?;
                    view.visible = true;
                }
            }
            Ok(())
        }

        pub(crate) fn hide(&mut self) {
            let Some(state) = &self.state else { return };
            let mut state = state.borrow_mut();
            if let State::Ready(view) = &mut *state {
                if view.visible && unsafe { view.controller.SetIsVisible(false) }.is_err() {
                    *state = State::Failed("Could not hide WebView2.".into());
                } else {
                    view.visible = false;
                }
            }
        }

        pub(crate) fn current_url(&self) -> Option<String> {
            let state = self.state.as_ref()?.borrow();
            let State::Ready(view) = &*state else { return None };
            view.source()
        }
    }

    fn refresh(cx: &AsyncWindowContext) {
        cx.spawn(async |cx| {
            let _ = cx.update(|window, _| window.refresh());
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_allows_web_addresses_only() {
        for allowed in ["about:blank", "https://example.org", "http://127.0.0.1:3000/"] {
            assert!(super::can_navigate(allowed), "{allowed}");
        }
        for blocked in [
            "https://",
            "file:///C:/Windows",
            "javascript:alert(1)",
            "mailto:a@example.org",
            "data:text/html,test",
            "https://example.org/\0",
        ] {
            assert!(!super::can_navigate(blocked), "{blocked}");
        }
    }
}
