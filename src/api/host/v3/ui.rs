use std::collections::HashMap;

use rand::RngExt;
use rand::distr::Alphanumeric;
use serde::{Deserialize, Serialize};
use frontbridge::runtime::AppHandle;
use tauri::Emitter;
use wasmtime::component::{Accessor, FutureReader, Resource};

use crate::bindings::astrobox::psys_host;

use crate::api::host::PluginCtx;

#[derive(Clone, Serialize)]
pub struct Element {
    id: String,
    r#type: ElementType,
    content: Option<String>,
    event_listeners: Vec<EventListener>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    props: HashMap<String, String>,
    styles: HashMap<&'static str, String>,
    width: Option<u32>,
    height: Option<u32>,
    without_default_styles: bool,
    children: Option<Vec<Element>>,
}

#[derive(Clone, Serialize)]
pub(crate) struct EventListener {
    id: String,
    event: Event,
}

#[derive(Clone, Serialize)]
pub(crate) enum Event {
    CLICK,
    HOVER,
    CHANGE,
    INPUT,
    FOCUS,
    BLUR,
    MOUSEENTER,
    MOUSELEAVE,
    POINTERDOWN,
    POINTERUP,
    POINTERMOVE,
    #[serde(rename = "KEY-DOWN")]
    KEYDOWN,
    #[serde(rename = "KEY-UP")]
    KEYUP,
    #[serde(rename = "LONG-PRESS")]
    LONGPRESS,
}

impl Into<Event> for psys_host::ui_v3::Event {
    fn into(self) -> Event {
        match self {
            psys_host::ui_v3::Event::Click => Event::CLICK,
            psys_host::ui_v3::Event::Hover => Event::HOVER,
            psys_host::ui_v3::Event::Change => Event::CHANGE,
            psys_host::ui_v3::Event::Input => Event::INPUT,
            psys_host::ui_v3::Event::Focus => Event::FOCUS,
            psys_host::ui_v3::Event::Blur => Event::BLUR,
            psys_host::ui_v3::Event::MouseEnter => Event::MOUSEENTER,
            psys_host::ui_v3::Event::MouseLeave => Event::MOUSELEAVE,
            psys_host::ui_v3::Event::PointerDown => Event::POINTERDOWN,
            psys_host::ui_v3::Event::PointerUp => Event::POINTERUP,
            psys_host::ui_v3::Event::PointerMove => Event::POINTERMOVE,
            psys_host::ui_v3::Event::KeyDown => Event::KEYDOWN,
            psys_host::ui_v3::Event::KeyUp => Event::KEYUP,
            psys_host::ui_v3::Event::LongPress => Event::LONGPRESS,
        }
    }
}
#[derive(Clone, Serialize)]
pub(crate) enum ElementType {
    BUTTON,
    INPUT,
    TEXTAREA,
    SWITCH,
    SLIDER,
    PROGRESS,
    SELECT,
    OPTION,
    IMAGE,
    VIDEO,
    AUDIO,
    SVG,
    DIV,
    SPAN,
    P,
    GRID,
    #[serde(rename = "SCROLL_AREA")]
    SCROLLAREA,
    CODE,
    CARD,
    #[serde(rename = "TABS_ROOT")]
    TABSROOT,
    #[serde(rename = "TABS_LIST")]
    TABSLIST,
    #[serde(rename = "TABS_TRIGGER")]
    TABSTRIGGER,
    #[serde(rename = "TABS_CONTENT")]
    TABSCONTENT,
    #[serde(rename = "CONTEXT_MENU_ROOT")]
    CONTEXTMENUROOT,
    #[serde(rename = "CONTEXT_MENU_TRIGGER")]
    CONTEXTMENUTRIGGER,
    #[serde(rename = "CONTEXT_MENU_CONTENT")]
    CONTEXTMENUCONTENT,
    #[serde(rename = "CONTEXT_MENU_ITEM")]
    CONTEXTMENUITEM,
    #[serde(rename = "CONTEXT_MENU_SEPARATOR")]
    CONTEXTMENUSEPARATOR,
    #[serde(rename = "DIALOG_ROOT")]
    DIALOGROOT,
    #[serde(rename = "DIALOG_TRIGGER")]
    DIALOGTRIGGER,
    #[serde(rename = "DIALOG_CONTENT")]
    DIALOGCONTENT,
    #[serde(rename = "DIALOG_TITLE")]
    DIALOGTITLE,
    #[serde(rename = "DIALOG_DESCRIPTION")]
    DIALOGDESCRIPTION,
    #[serde(rename = "DIALOG_CLOSE")]
    DIALOGCLOSE,
    #[serde(rename = "DROPDOWN_MENU_ROOT")]
    DROPDOWNMENUROOT,
    #[serde(rename = "DROPDOWN_MENU_TRIGGER")]
    DROPDOWNMENUTRIGGER,
    #[serde(rename = "DROPDOWN_MENU_CONTENT")]
    DROPDOWNMENUCONTENT,
    #[serde(rename = "DROPDOWN_MENU_ITEM")]
    DROPDOWNMENUITEM,
    #[serde(rename = "DROPDOWN_MENU_SEPARATOR")]
    DROPDOWNMENUSEPARATOR,
    TOOLTIP,
    CHECKBOX,
    SEPARATOR,
    BADGE,
}
impl Into<ElementType> for psys_host::ui_v3::ElementType {
    fn into(self) -> ElementType {
        match self {
            psys_host::ui_v3::ElementType::Button => ElementType::BUTTON,
            psys_host::ui_v3::ElementType::Input => ElementType::INPUT,
            psys_host::ui_v3::ElementType::Textarea => ElementType::TEXTAREA,
            psys_host::ui_v3::ElementType::Switch => ElementType::SWITCH,
            psys_host::ui_v3::ElementType::Slider => ElementType::SLIDER,
            psys_host::ui_v3::ElementType::Progress => ElementType::PROGRESS,
            psys_host::ui_v3::ElementType::Select => ElementType::SELECT,
            psys_host::ui_v3::ElementType::Option => ElementType::OPTION,
            psys_host::ui_v3::ElementType::Image => ElementType::IMAGE,
            psys_host::ui_v3::ElementType::Video => ElementType::VIDEO,
            psys_host::ui_v3::ElementType::Audio => ElementType::AUDIO,
            psys_host::ui_v3::ElementType::Svg => ElementType::SVG,
            psys_host::ui_v3::ElementType::Div => ElementType::DIV,
            psys_host::ui_v3::ElementType::Span => ElementType::SPAN,
            psys_host::ui_v3::ElementType::P => ElementType::P,
            psys_host::ui_v3::ElementType::Grid => ElementType::GRID,
            psys_host::ui_v3::ElementType::ScrollArea => ElementType::SCROLLAREA,
            psys_host::ui_v3::ElementType::Code => ElementType::CODE,
            psys_host::ui_v3::ElementType::Card => ElementType::CARD,
            psys_host::ui_v3::ElementType::TabsRoot => ElementType::TABSROOT,
            psys_host::ui_v3::ElementType::TabsList => ElementType::TABSLIST,
            psys_host::ui_v3::ElementType::TabsTrigger => ElementType::TABSTRIGGER,
            psys_host::ui_v3::ElementType::TabsContent => ElementType::TABSCONTENT,
            psys_host::ui_v3::ElementType::ContextMenuRoot => ElementType::CONTEXTMENUROOT,
            psys_host::ui_v3::ElementType::ContextMenuTrigger => ElementType::CONTEXTMENUTRIGGER,
            psys_host::ui_v3::ElementType::ContextMenuContent => ElementType::CONTEXTMENUCONTENT,
            psys_host::ui_v3::ElementType::ContextMenuItem => ElementType::CONTEXTMENUITEM,
            psys_host::ui_v3::ElementType::ContextMenuSeparator => {
                ElementType::CONTEXTMENUSEPARATOR
            }
            psys_host::ui_v3::ElementType::DialogRoot => ElementType::DIALOGROOT,
            psys_host::ui_v3::ElementType::DialogTrigger => ElementType::DIALOGTRIGGER,
            psys_host::ui_v3::ElementType::DialogContent => ElementType::DIALOGCONTENT,
            psys_host::ui_v3::ElementType::DialogTitle => ElementType::DIALOGTITLE,
            psys_host::ui_v3::ElementType::DialogDescription => ElementType::DIALOGDESCRIPTION,
            psys_host::ui_v3::ElementType::DialogClose => ElementType::DIALOGCLOSE,
            psys_host::ui_v3::ElementType::DropdownMenuRoot => ElementType::DROPDOWNMENUROOT,
            psys_host::ui_v3::ElementType::DropdownMenuTrigger => ElementType::DROPDOWNMENUTRIGGER,
            psys_host::ui_v3::ElementType::DropdownMenuContent => ElementType::DROPDOWNMENUCONTENT,
            psys_host::ui_v3::ElementType::DropdownMenuItem => ElementType::DROPDOWNMENUITEM,
            psys_host::ui_v3::ElementType::DropdownMenuSeparator => {
                ElementType::DROPDOWNMENUSEPARATOR
            }
            psys_host::ui_v3::ElementType::Tooltip => ElementType::TOOLTIP,
            psys_host::ui_v3::ElementType::Checkbox => ElementType::CHECKBOX,
            psys_host::ui_v3::ElementType::Separator => ElementType::SEPARATOR,
            psys_host::ui_v3::ElementType::Badge => ElementType::BADGE,
        }
    }
}

impl Element {
    // ---- 与 wasmtime 版本无关的访问器 ----
    //
    // Element 本身是纯数据结构，Level 2/3（wasmtime 38）和 Level 4（wasmtime 48）
    // 共用同一份。字段是私有的，所以跨模块的构建器实现通过下面这几个方法改它，
    // 避免把字段暴露出去、也避免为 Level 4 再复制一份结构体。

    pub(crate) fn set_style(&mut self, key: &'static str, value: String) {
        let _ = self.styles.insert(key, value);
    }

    pub(crate) fn set_content(&mut self, content: Option<String>) {
        self.content = content;
    }

    pub(crate) fn set_prop(&mut self, name: String, value: String) {
        let _ = self.props.insert(name, value);
    }

    /// 像素宽度。`None` 表示用的是百分比等非像素值（与 `set_style("width", ..)` 配合）。
    pub(crate) fn set_width_px(&mut self, width: Option<u32>) {
        self.width = width;
    }

    pub(crate) fn set_height_px(&mut self, height: Option<u32>) {
        self.height = height;
    }

    pub(crate) fn set_without_default_styles(&mut self) {
        self.without_default_styles = true;
    }

    pub(crate) fn push_child(&mut self, child: Element) {
        match &mut self.children {
            Some(children) => children.push(child),
            None => self.children = Some(vec![child]),
        }
    }

    pub(crate) fn push_event_listener(&mut self, event: Event, id: String) {
        self.event_listeners.push(EventListener { id, event });
    }

    pub(crate) fn new(type_: ElementType, content: Option<String>) -> Self {
        Self {
            id: rand::rng()
                .sample_iter(Alphanumeric)
                .take(16)
                .map(char::from)
                .collect(),
            r#type: type_,
            content,
            props: HashMap::new(),
            styles: HashMap::new(),
            width: None,
            height: None,
            without_default_styles: false,
            children: None,
            event_listeners: Vec::new(),
        }
    }
}

fn take_or_clone_element(
    ctx: &mut PluginCtx,
    element: Resource<Element>,
) -> wasmtime::Result<Element> {
    if element.owned() {
        ctx.table.delete(element).map_err(Into::into)
    } else {
        let el = ctx.table.get(&element)?;
        Ok(el.clone())
    }
}

fn return_owned_element(
    ctx: &mut PluginCtx,
    element: Resource<Element>,
) -> wasmtime::Result<Resource<Element>> {
    if element.owned() {
        Ok(element)
    } else {
        let el = ctx.table.get(&element)?;
        ctx.table.push(el.clone()).map_err(Into::into)
    }
}

impl psys_host::ui_v3::Host for PluginCtx {
    fn render(&mut self, id: String, element: Resource<Element>) -> wasmtime::Result<()> {
        let el = take_or_clone_element(self, element)?;
        let json = match serde_json::to_string(&el) {
            Ok(value) => value,
            Err(err) => {
                log::error!(
                    "[pluginsystem] failed to serialize plugin ui render payload for {}: {err}",
                    self.plugin_name()
                );
                return Ok(());
            }
        };

        let _ = self.app_handle.emit(
            "plugin-ui-render",
            serde_json::json!({
                "name": self.plugin_name(),
                "id": id,
                "ui": json
            }),
        );

        Ok(())
    }

    fn render_to_text_card(&mut self, id: String, text: String) -> wasmtime::Result<()> {
        let _ = self.app_handle.emit(
            "plugin-ui-render-to-text-card",
            serde_json::json!({
                "name": self.plugin_name(),
                "id": id,
                "text": text
            }),
        );

        Ok(())
    }
}

const FRONT_RENDER_SIZE_METHOD: &str = "host/ui/render_size";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RenderSizeRequest {
    plugin: String,
}

#[derive(Deserialize)]
struct RenderSizeResponse {
    #[serde(default)]
    width: f64,
    #[serde(default)]
    height: f64,
}

fn clamp_dimension(value: f64) -> u32 {
    if value.is_finite() && value > 0.0 {
        value.floor() as u32
    } else {
        0
    }
}

const RENDER_SIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(800);

/// 与 wasmtime 版本无关的渲染区域尺寸查询，返回 `(width, height)`。
///
/// Level 4 用的是自己那套 bindgen 类型（`RenderSize` 不是同一个类型），所以真正
/// 的查询逻辑放在这里共用，两边各自把元组包成自己的 record。
pub(crate) async fn fetch_render_size_raw(
    app_handle: &AppHandle,
    plugin_name: String,
) -> (u32, u32) {
    let payload = RenderSizeRequest {
        plugin: plugin_name.clone(),
    };
    let request = frontbridge::invoke_frontend::<RenderSizeResponse, _>(
        app_handle,
        FRONT_RENDER_SIZE_METHOD,
        payload,
    );
    match tokio::time::timeout(RENDER_SIZE_TIMEOUT, request).await {
        Ok(Ok(resp)) => (clamp_dimension(resp.width), clamp_dimension(resp.height)),
        Ok(Err(err)) => {
            log::warn!(
                "[plugin:{}] failed to query ui render size: {err}",
                plugin_name
            );
            (0, 0)
        }
        Err(_) => {
            log::warn!("[plugin:{}] ui render size query timed out", plugin_name);
            (0, 0)
        }
    }
}

async fn fetch_render_size(
    app_handle: &AppHandle,
    plugin_name: String,
) -> psys_host::ui_v3::RenderSize {
    let (width, height) = fetch_render_size_raw(app_handle, plugin_name).await;
    psys_host::ui_v3::RenderSize { width, height }
}

impl psys_host::ui_v3::HostWithStore for PluginCtx {
    fn get_render_size<T>(
        accessor: &Accessor<T, Self>,
    ) -> impl core::future::Future<Output = FutureReader<psys_host::ui_v3::RenderSize>> + Send {
        let instance = accessor.instance();
        let app_handle = accessor.with(|mut access| access.get().app_handle());
        let plugin_name = accessor.with(|mut access| access.get().plugin_name().to_string());
        let future = accessor.with(|mut access| {
            FutureReader::new(instance, &mut access, async move {
                let size = fetch_render_size(&app_handle, plugin_name).await;
                Ok::<psys_host::ui_v3::RenderSize, anyhow::Error>(size)
            })
        });
        async move { future }
    }
}
impl psys_host::ui_v3::HostElement for PluginCtx {
    fn new(
        &mut self,
        element_type: psys_host::ui_v3::ElementType,
        content: Option<String>,
    ) -> wasmtime::Result<Resource<Element>> {
        let id = self
            .table
            .push(Element::new(element_type.into(), content))?;
        Ok(id)
    }

    fn content(
        &mut self,
        self_: Resource<Element>,
        content: Option<String>,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.content = content;
        return_owned_element(self, self_)
    }

    fn prop(
        &mut self,
        self_: Resource<Element>,
        name: String,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.props.insert(name, value);
        return_owned_element(self, self_)
    }

    fn flex(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("display", "flex".to_string());
        return_owned_element(self, self_)
    }

    fn flex_direction(
        &mut self,
        self_: Resource<Element>,
        direction: psys_host::ui_v3::FlexDirection,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let value = match direction {
            psys_host::ui_v3::FlexDirection::Row => "row",
            psys_host::ui_v3::FlexDirection::Column => "column",
            psys_host::ui_v3::FlexDirection::RowReverse => "row-reverse",
            psys_host::ui_v3::FlexDirection::ColumnReverse => "column-reverse",
        };
        let _ = el.styles.insert("flex-direction", value.to_string());
        return_owned_element(self, self_)
    }

    fn margin(
        &mut self,
        self_: Resource<Element>,
        margin: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("margin", format!("{}px", margin));
        return_owned_element(self, self_)
    }

    fn margin_top(
        &mut self,
        self_: Resource<Element>,
        margin: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("margin-top", format!("{}px", margin));
        return_owned_element(self, self_)
    }

    fn margin_bottom(
        &mut self,
        self_: Resource<Element>,
        margin: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("margin-bottom", format!("{}px", margin));
        return_owned_element(self, self_)
    }

    fn margin_left(
        &mut self,
        self_: Resource<Element>,
        margin: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("margin-left", format!("{}px", margin));
        return_owned_element(self, self_)
    }

    fn margin_right(
        &mut self,
        self_: Resource<Element>,
        margin: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("margin-right", format!("{}px", margin));
        return_owned_element(self, self_)
    }

    fn padding(
        &mut self,
        self_: Resource<Element>,
        padding: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("padding", format!("{}px", padding));
        return_owned_element(self, self_)
    }

    fn padding_top(
        &mut self,
        self_: Resource<Element>,
        padding: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("padding-top", format!("{}px", padding));
        return_owned_element(self, self_)
    }

    fn padding_bottom(
        &mut self,
        self_: Resource<Element>,
        padding: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("padding-bottom", format!("{}px", padding));
        return_owned_element(self, self_)
    }

    fn padding_left(
        &mut self,
        self_: Resource<Element>,
        padding: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("padding-left", format!("{}px", padding));
        return_owned_element(self, self_)
    }

    fn padding_right(
        &mut self,
        self_: Resource<Element>,
        padding: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("padding-right", format!("{}px", padding));
        return_owned_element(self, self_)
    }

    fn align_center(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("align-items", "center".to_string());
        return_owned_element(self, self_)
    }

    fn align_end(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("align-items", "flex-end".to_string());
        return_owned_element(self, self_)
    }

    fn align_start(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("align-items", "flex-start".to_string());
        return_owned_element(self, self_)
    }

    fn justify_center(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("justify-content", "center".to_string());
        return_owned_element(self, self_)
    }

    fn justify_start(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el
            .styles
            .insert("justify-content", "flex-start".to_string());
        return_owned_element(self, self_)
    }

    fn justify_end(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("justify-content", "flex-end".to_string());
        return_owned_element(self, self_)
    }

    fn bg(
        &mut self,
        self_: Resource<Element>,
        color: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("background", color);
        return_owned_element(self, self_)
    }

    fn text_color(
        &mut self,
        self_: Resource<Element>,
        color: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("color", color);
        return_owned_element(self, self_)
    }

    fn size(&mut self, self_: Resource<Element>, size: u32) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("font-size", format!("{}px", size));
        return_owned_element(self, self_)
    }

    fn width(
        &mut self,
        self_: Resource<Element>,
        width: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.width = Some(width);
        let _ = el.styles.insert("width", format!("{}px", width));
        return_owned_element(self, self_)
    }

    fn width_full(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.width = None;
        let _ = el.styles.insert("width", "100%".to_string());
        return_owned_element(self, self_)
    }

    fn width_half(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.width = None;
        let _ = el.styles.insert("width", "50%".to_string());
        return_owned_element(self, self_)
    }

    fn height(
        &mut self,
        self_: Resource<Element>,
        height: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.height = Some(height);
        let _ = el.styles.insert("height", format!("{}px", height));
        return_owned_element(self, self_)
    }

    fn height_full(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.height = None;
        let _ = el.styles.insert("height", "100%".to_string());
        return_owned_element(self, self_)
    }

    fn height_half(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.height = None;
        let _ = el.styles.insert("height", "50%".to_string());
        return_owned_element(self, self_)
    }

    fn radius(
        &mut self,
        self_: Resource<Element>,
        radius: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("border-radius", format!("{}px", radius));
        return_owned_element(self, self_)
    }

    fn border(
        &mut self,
        self_: Resource<Element>,
        width: u32,
        color: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el
            .styles
            .insert("border", format!("{}px solid {}", width, color));
        return_owned_element(self, self_)
    }

    fn child(
        &mut self,
        self_: Resource<Element>,
        child: Resource<Element>,
    ) -> wasmtime::Result<Resource<Element>> {
        let child_el = take_or_clone_element(self, child)?;
        let el = self.table.get_mut(&self_)?;
        if let Some(children) = &mut el.children {
            children.push(child_el);
        } else {
            el.children = Some(vec![child_el]);
        }
        return_owned_element(self, self_)
    }

    fn on(
        &mut self,
        self_: Resource<Element>,
        event: psys_host::ui_v3::Event,
        id: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.event_listeners.push(EventListener {
            id,
            event: event.into(),
        });
        return_owned_element(self, self_)
    }

    fn drop(&mut self, rep: Resource<Element>) -> wasmtime::Result<()> {
        if rep.owned() {
            let el = self.table.delete(rep)?;
            Ok(drop(el))
        } else {
            Ok(())
        }
    }

    fn relative(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("position", "relative".to_string());
        return_owned_element(self, self_)
    }

    fn absolute(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("position", "absolute".to_string());
        return_owned_element(self, self_)
    }

    fn grid_template_columns(
        &mut self,
        self_: Resource<Element>,
        columns: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("grid-template-columns", columns);
        return_owned_element(self, self_)
    }

    fn gap(
        &mut self,
        self_: Resource<Element>,
        spacing: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("gap", format!("{}px", spacing));
        return_owned_element(self, self_)
    }

    fn max_width(
        &mut self,
        self_: Resource<Element>,
        width: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("max-width", format!("{}px", width));
        return_owned_element(self, self_)
    }

    fn max_height(
        &mut self,
        self_: Resource<Element>,
        height: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("max-height", format!("{}px", height));
        return_owned_element(self, self_)
    }

    fn min_width(
        &mut self,
        self_: Resource<Element>,
        width: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("min-width", format!("{}px", width));
        return_owned_element(self, self_)
    }

    fn min_height(
        &mut self,
        self_: Resource<Element>,
        height: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("min-height", format!("{}px", height));
        return_owned_element(self, self_)
    }

    fn scroll_top(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("scroll-top", position.to_string());
        return_owned_element(self, self_)
    }

    fn scroll_left(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("scroll-left", position.to_string());
        return_owned_element(self, self_)
    }

    fn scroll_to(
        &mut self,
        self_: Resource<Element>,
        top: u32,
        left: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("scroll-top", top.to_string());
        let _ = el.styles.insert("scroll-left", left.to_string());
        return_owned_element(self, self_)
    }

    fn scroll_behavior(
        &mut self,
        self_: Resource<Element>,
        behavior: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("scroll-behavior", behavior);
        return_owned_element(self, self_)
    }

    fn flex_grow(
        &mut self,
        self_: Resource<Element>,
        value: f32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("flex-grow", value.to_string());
        return_owned_element(self, self_)
    }

    fn flex_shrink(
        &mut self,
        self_: Resource<Element>,
        value: f32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("flex-shrink", value.to_string());
        return_owned_element(self, self_)
    }

    fn top(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("top", format!("{}px", position));
        return_owned_element(self, self_)
    }

    fn bottom(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("bottom", format!("{}px", position));
        return_owned_element(self, self_)
    }

    fn left(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("left", format!("{}px", position));
        return_owned_element(self, self_)
    }

    fn right(
        &mut self,
        self_: Resource<Element>,
        position: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("right", format!("{}px", position));
        return_owned_element(self, self_)
    }

    fn opacity(
        &mut self,
        self_: Resource<Element>,
        opacity: f32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("opacity", format!("{}", opacity));
        return_owned_element(self, self_)
    }

    fn transition(
        &mut self,
        self_: Resource<Element>,
        transition: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("transition", transition);
        return_owned_element(self, self_)
    }

    fn transform(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("transform", value);
        return_owned_element(self, self_)
    }

    fn transform_origin(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("transform-origin", value);
        return_owned_element(self, self_)
    }

    fn animation(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation", value);
        return_owned_element(self, self_)
    }

    fn animation_name(
        &mut self,
        self_: Resource<Element>,
        name: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-name", name);
        return_owned_element(self, self_)
    }

    fn animation_duration_ms(
        &mut self,
        self_: Resource<Element>,
        ms: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-duration", format!("{}ms", ms));
        return_owned_element(self, self_)
    }

    fn animation_delay_ms(
        &mut self,
        self_: Resource<Element>,
        ms: u32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-delay", format!("{}ms", ms));
        return_owned_element(self, self_)
    }

    fn animation_easing(
        &mut self,
        self_: Resource<Element>,
        easing: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-timing-function", easing);
        return_owned_element(self, self_)
    }

    fn animation_iteration_count(
        &mut self,
        self_: Resource<Element>,
        count: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-iteration-count", count);
        return_owned_element(self, self_)
    }

    fn animation_direction(
        &mut self,
        self_: Resource<Element>,
        direction: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-direction", direction);
        return_owned_element(self, self_)
    }

    fn animation_fill_mode(
        &mut self,
        self_: Resource<Element>,
        fill_mode: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-fill-mode", fill_mode);
        return_owned_element(self, self_)
    }

    fn animation_play_state(
        &mut self,
        self_: Resource<Element>,
        play_state: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-play-state", play_state);
        return_owned_element(self, self_)
    }

    fn animation_preset(
        &mut self,
        self_: Resource<Element>,
        name: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("animation-preset", name);
        return_owned_element(self, self_)
    }

    fn will_change(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("will-change", value);
        return_owned_element(self, self_)
    }

    fn filter(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("filter", value);
        return_owned_element(self, self_)
    }

    fn backdrop_filter(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("backdrop-filter", value);
        return_owned_element(self, self_)
    }

    fn perspective(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("perspective", value);
        return_owned_element(self, self_)
    }

    fn backface_visibility(
        &mut self,
        self_: Resource<Element>,
        value: String,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("backface-visibility", value);
        return_owned_element(self, self_)
    }

    fn without_default_styles(
        &mut self,
        self_: Resource<Element>,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        el.without_default_styles = true;
        return_owned_element(self, self_)
    }

    fn autofocus(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("autofocus", "true".to_string());
        return_owned_element(self, self_)
    }

    fn tab_index(
        &mut self,
        self_: Resource<Element>,
        index: i32,
    ) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("tab-index", index.to_string());
        return_owned_element(self, self_)
    }

    fn z_index(&mut self, self_: Resource<Element>, z: i32) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("z-index", z.to_string());
        return_owned_element(self, self_)
    }

    fn disabled(&mut self, self_: Resource<Element>) -> wasmtime::Result<Resource<Element>> {
        let el = self.table.get_mut(&self_)?;
        let _ = el.styles.insert("disabled", "true".to_string());
        return_owned_element(self, self_)
    }
}
