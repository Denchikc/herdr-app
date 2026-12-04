//! Native browser blocks in the window layout. The address bar is GPUI.

use super::*;
use crate::webview::BrowserView;
use gpui_base::Button;
use gpui_base::input::{Input, InputAccessibility, InputEditorStyle, InputEvent, InputState};
use url::{Host, Url};

const BAD_ADDRESS: &str = "Enter a web address such as example.com or localhost:3000.";

fn address(value: &str) -> Option<String> {
    let value = value.trim();
    if value.contains('\0') {
        return None;
    }
    if value.eq_ignore_ascii_case("about:blank") {
        return Some("about:blank".into());
    }
    if let Ok(url) = Url::parse(value)
        && matches!(url.scheme(), "http" | "https") && url.has_host()
    {
        return Some(url.into());
    }
    // Inferring an address is only for domains and local addresses, never custom schemes.
    if value.contains("://") || value.starts_with(['/', '\\']) {
        return None;
    }
    if let Ok(ip) = value.parse::<std::net::Ipv6Addr>() {
        return Some(format!("http://[{ip}]/"));
    }
    let mut url = Url::parse(&format!("https://{value}")).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    match url.host()? {
        Host::Ipv4(_) | Host::Ipv6(_) | Host::Domain("localhost" | "localhost.") => {
            url.set_scheme("http").ok()?;
        }
        Host::Domain(domain) if domain.trim_end_matches('.').contains('.') => {}
        _ => return None,
    }
    Some(url.into())
}

pub(super) struct Pane {
    start: String,
    input: Entity<InputState>,
    page: Rc<RefCell<Page>>,
    _enter: Subscription,
}

#[derive(Default)]
struct Page {
    view: BrowserView,
    bounds: Option<Bounds<Pixels>>,
    requested: Option<String>,
    generation: u64,
    displayed: String,
    source: Option<String>,
    address_error: Option<&'static str>,
    load_error: Option<String>,
}

impl Page {
    fn navigate(&mut self, value: &str) {
        let Some(requested) = address(value) else {
            self.address_error = Some(BAD_ADDRESS);
            return;
        };
        self.displayed = value.to_owned();
        self.requested = Some(requested);
        self.generation += 1;
        self.address_error = None;
        if self.load_error.take().is_some() {
            self.view = BrowserView::default();
            self.source = None;
        }
    }

    fn close(&mut self) {
        self.view = BrowserView::default();
        self.requested = None;
        self.source = None;
        self.address_error = None;
        self.load_error = None;
    }

    fn sync(&mut self, input: &Entity<InputState>, window: &mut Window, cx: &mut App) -> bool {
        let (Some(bounds), Some(url)) = (self.bounds, self.requested.as_deref()) else {
            self.view.hide();
            return false;
        };
        let error = self.view.show(window, cx, bounds, (url, self.generation)).err().map(|e| format!("{e:#}"));
        if error.is_some() {
            self.view.hide();
        }
        let source = self.view.current_url();
        let changed = self.load_error != error || self.source != source;
        if self.source != source && let Some(url) = &source
            && input.read(cx).value().as_ref() == self.displayed
        {
            input.update(cx, |state, cx| state.set_value(url, window, cx));
            self.displayed.clone_from(url);
        }
        self.load_error = error;
        self.source = source;
        changed
    }
}

impl Pane {
    fn new(start: String, window: &mut Window, cx: &mut Context<AppWindow>) -> Self {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("Enter an address").default_value(start.clone());
            state.set_accessibility(InputAccessibility::new(Some(Role::TextInput)).with_label(Some("Browser address".into())));
            state
        });
        let mut page = Page::default();
        page.navigate(&start);
        let page = Rc::new(RefCell::new(page));
        let on_enter = page.clone();
        let enter = cx.subscribe(&input, move |_, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                on_enter.borrow_mut().navigate(&input.read(cx).value());
                cx.notify();
            }
        });
        Self { start, input, page, _enter: enter }
    }

    fn render(&self, id: &str, cx: &mut Context<AppWindow>) -> AnyElement {
        let page = self.page.borrow();
        let address_error = page.address_error;
        let message = if let Some(error) = &page.load_error {
            format!("WebView2 could not open: {error}")
        } else if page.requested.is_none() {
            "Enter an address and press Enter or Go.".to_owned()
        } else if page.source.is_none() {
            "Starting WebView2…".to_owned()
        } else {
            String::new()
        };
        let open = page.requested.is_some();
        drop(page);

        let measure = self.page.clone();
        let body = canvas(move |bounds, window, _| {
            let bounds = bounds.intersect(&window.content_mask().bounds);
            measure.borrow_mut().bounds = (!bounds.is_empty()).then_some(bounds);
        }, |_, _, _, _| {}).absolute().size_full();

        let input = self.input.clone();
        let page = self.page.clone();
        let go = toolbar_button("Go", "Open web address").on_click(cx.listener(move |_, _, _, cx| {
            page.borrow_mut().navigate(&input.read(cx).value());
            cx.notify();
        }));
        let input = self.input.clone();
        let page = self.page.clone();
        let (action, label) = if open { ("Reload", "Reload web page") } else { ("Show", "Show web page") };
        let reload = toolbar_button(action, label).on_click(cx.listener(move |_, _, _, cx| {
            let mut page = page.borrow_mut();
            let target = page.source.as_deref().map_or_else(|| input.read(cx).value().to_string(), str::to_owned);
            let displayed = page.displayed.clone();
            let current = page.source.is_some();
            page.navigate(&target);
            if current {
                page.displayed = displayed;
            }
            cx.notify();
        }));
        let page = self.page.clone();
        let close = toolbar_button("Close", "Close web page").disabled(!open).on_click(cx.listener(move |_, _, _, cx| {
            page.borrow_mut().close();
            cx.notify();
        }));
        div().id(SharedString::from(format!("browser-{id}"))).size_full().min_w_0().min_h_0().flex().flex_col()
            .child(div().flex_none().h(settings::z(40.0)).flex().items_center().gap_1().px_2()
                .bg(c("chrome")).border_b_1().border_color(c("border"))
                .child(div().flex_1().min_w_0().h(settings::z(28.0)).px_1().overflow_hidden()
                    .bg(c("input")).rounded_md().child(Input::new(&self.input)))
                .child(go).child(reload).child(close))
            .when_some(address_error, |d, error| d.child(div().flex_none().p_2().text_sm().text_color(c("blocked")).child(error)))
            .child(div().flex_1().min_h_0().relative().overflow_hidden().bg(c("surface"))
                .child(body)
                .when(!message.is_empty(), |d| d.child(div().p_3().text_sm().text_color(c("muted")).child(message))))
            .into_any_element()
    }
}

fn toolbar_button(text: &'static str, label: &'static str) -> Button {
    Button::new(text).accessibility_label(label).flex_none().h(settings::z(28.0)).px_2().rounded_md().text_sm()
        .bg(c("surface")).cursor_pointer().hover(|s| s.bg(c("raised"))).focus(|s| s.bg(c("raised")))
        .styles(|s| s.disabled(|s| s.text_color(c("muted"))))
        .child(text)
}

impl AppWindow {
    pub(super) fn prepare_browsers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !cfg!(windows) {
            return;
        }
        let mut browsers = std::mem::take(&mut self.browsers);
        let chrome = self.shown_chrome();
        browsers.retain(|id, pane| matches!(chrome.find(id).and_then(Node::content),
            Some(Content::Browser { browser, .. }) if browser == &pane.start));
        for node in chrome.visible_blocks() {
            if let Some(Content::Browser { browser, .. }) = node.content() {
                let pane = browsers.entry(node.id.clone()).or_insert_with(|| Pane::new(browser.clone(), window, cx));
                pane.input.update(cx, |state, _| state.set_editor_style(InputEditorStyle {
                    foreground: c("foreground"),
                    muted_foreground: c("muted"),
                    background: c("input"),
                    border: c("border"),
                    selection: c("selection"),
                    caret: c("foreground"),
                    ..InputEditorStyle::default()
                }));
            }
        }
        for pane in browsers.values() {
            pane.page.borrow_mut().bounds = None;
        }
        self.browsers = browsers;
    }

    pub(super) fn render_browser(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        if let Some(pane) = self.browsers.get(id) {
            return pane.render(id, cx);
        }
        let message = if cfg!(windows) { "Add browser blocks to the window layout." } else { "Browser blocks require WebView2 on Windows." };
        div().size_full().p_3().text_sm().text_color(c("muted")).child(message).into_any_element()
    }

    pub(super) fn browser_tracker(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.browsers.is_empty() {
            return None;
        }
        let view_id = cx.entity_id();
        let panes: Vec<_> = self.browsers.values().map(|pane| (pane.input.clone(), pane.page.clone())).collect();
        let floats: Vec<_> = visible_nodes(self.shown_chrome()).into_iter().flat_map(|node| &node.floating)
            .filter(|float| !float.hidden).map(|float| floats::slot(&float.id)).collect();
        let bounds = self.bounds.clone();
        let covered = !self.overlays.is_empty() || self.pane_drag.is_some();
        Some(canvas(|_, _, _| (), move |_, _, window, cx| {
            // A child HWND is above the GPUI scene. Hide it while a window overlay or drag preview is present.
            window.defer(cx, move |window, cx| {
                let bounds = bounds.borrow();
                for (input, page) in panes {
                    let mut page = page.borrow_mut();
                    if covered || !window.is_visible() || page.bounds.is_some_and(|page| {
                        floats.iter().any(|slot| bounds.get(slot).is_some_and(|float| float.intersects(&page)))
                    }) {
                        page.view.hide();
                    } else if page.sync(&input, window, cx) {
                        cx.notify(view_id);
                    }
                }
            });
        }).absolute().size_full().into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::address;

    #[test]
    fn addresses_infer_the_scheme_or_require_a_web_url() {
        for (value, expected) in [
            (" about:blank ", "about:blank"),
            (" example.com/docs ", "https://example.com/docs"),
            ("localhost:3000", "http://localhost:3000/"),
            ("127.0.0.1:8000", "http://127.0.0.1:8000/"),
            ("[::1]:5173", "http://[::1]:5173/"),
            ("::1", "http://[::1]/"),
            ("http://example.com", "http://example.com/"),
        ] {
            assert_eq!(address(value).as_deref(), Some(expected), "{value}");
        }
        for value in ["", "just some text", "file:///C:/Windows", "javascript:alert(1)", "mailto:name@example.com", "ftp://example.com", "custom.scheme://example.com"] {
            assert_eq!(address(value), None, "{value}");
        }
    }
}
