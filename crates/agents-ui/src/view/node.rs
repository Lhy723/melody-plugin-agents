//! `ViewNode` 构造小工具。
//!
//! 宿主节点全是「字段多、默认值散落在 `serde(default)` 里」的枚举变体，直接写
//! 结构体字面量会让每个页面函数都长成一堵墙。这里只做三件事：补齐默认值、
//! 把「常用组合」收成一行、保证颜色一律走 [`ColorToken`]（本文件不出现任何色值）。

use agents_protocol::{
    AccordionItem, ButtonStyle, ColorToken, ControlSize, RadiusToken, Spacing, StackAlign,
    StackJustify, TabSpec, TextSize, TextStyle, ViewNode,
};

use crate::model::{option, ViewSelectOption};

/// 纵向堆叠（默认间距、拉伸对齐）。
pub(crate) fn vstack(children: Vec<ViewNode>) -> ViewNode {
    ViewNode::VStack {
        gap: Spacing::Md,
        align: StackAlign::Stretch,
        justify: StackJustify::Start,
        children,
    }
}

/// 指定间距的纵向堆叠。
pub(crate) fn vstack_gap(gap: Spacing, children: Vec<ViewNode>) -> ViewNode {
    ViewNode::VStack {
        gap,
        align: StackAlign::Stretch,
        justify: StackJustify::Start,
        children,
    }
}

/// 横向堆叠（垂直居中）。
pub(crate) fn hstack(children: Vec<ViewNode>) -> ViewNode {
    ViewNode::HStack {
        gap: Spacing::Sm,
        align: StackAlign::Center,
        justify: StackJustify::Start,
        wrap: false,
        children,
    }
}

/// 横向堆叠（垂直居中 + 可换行）。
pub(crate) fn hstack_wrap(children: Vec<ViewNode>) -> ViewNode {
    ViewNode::HStack {
        gap: Spacing::Sm,
        align: StackAlign::Center,
        justify: StackJustify::Start,
        wrap: true,
        children,
    }
}

/// 普通正文。
pub(crate) fn text(content: impl Into<String>) -> ViewNode {
    ViewNode::Text {
        id: None,
        content: content.into(),
        style: TextStyle::default(),
    }
}

/// 小号次要文字。
pub(crate) fn muted_text(content: impl Into<String>) -> ViewNode {
    ViewNode::Text {
        id: None,
        content: content.into(),
        style: TextStyle {
            size: TextSize::Sm,
            color: ColorToken::Muted,
            ..TextStyle::default()
        },
    }
}

/// 角标。
pub(crate) fn badge(label: impl Into<String>, tone: ColorToken) -> ViewNode {
    ViewNode::Badge {
        label: label.into(),
        tone,
    }
}

/// 小号按钮（侧栏、表格行内用）。
pub(crate) fn small_button(id: &str, label: impl Into<String>, icon: Option<&str>) -> ViewNode {
    ViewNode::Button {
        id: id.to_string(),
        label: label.into(),
        style: ButtonStyle::Secondary,
        disabled: false,
        icon: icon.map(str::to_string),
        tooltip: None,
        loading: false,
        size: ControlSize::Sm,
    }
}

/// 图标按钮：没有可见文案，靠 `tooltip` 表达语义（宿主允许纯图标按钮）。
pub(crate) fn icon_button(id: &str, icon: &str, tooltip: &str) -> ViewNode {
    ViewNode::Button {
        id: id.to_string(),
        label: String::new(),
        style: ButtonStyle::Ghost,
        disabled: false,
        icon: Some(icon.to_string()),
        tooltip: Some(tooltip.to_string()),
        loading: false,
        size: ControlSize::Sm,
    }
}

/// 带 id 的容器（用于整块替换）。
pub(crate) fn boxed(id: &str, padding: Spacing, child: ViewNode) -> ViewNode {
    ViewNode::Box {
        context_menu: Vec::new(),
        id: Some(id.to_string()),
        padding,
        radius: RadiusToken::None,
        background: None,
        border: None,
        max_width: None,
        clickable: false,
        accept_drops: false,
        child: Box::new(child),
    }
}

/// 可点击的卡片容器（id 必填，宿主靠它路由 `BoxClick`）。
pub(crate) fn clickable_box(id: &str, padding: Spacing, child: ViewNode) -> ViewNode {
    ViewNode::Box {
        context_menu: Vec::new(),
        id: Some(id.to_string()),
        padding,
        radius: RadiusToken::Sm,
        background: Some(ColorToken::Surface),
        border: Some(ColorToken::Border),
        max_width: None,
        clickable: true,
        accept_drops: false,
        child: Box::new(child),
    }
}

/// 无 id 的普通容器。
pub(crate) fn plain_box(padding: Spacing, child: ViewNode) -> ViewNode {
    ViewNode::Box {
        context_menu: Vec::new(),
        id: None,
        padding,
        radius: RadiusToken::None,
        background: None,
        border: None,
        max_width: None,
        clickable: false,
        accept_drops: false,
        child: Box::new(child),
    }
}

/// 可接收文件拖放的容器：宿主在它上面松手时回 `files_dropped{target_id}`。
pub(crate) fn drop_boxed(id: &str, padding: Spacing, child: ViewNode) -> ViewNode {
    ViewNode::Box {
        context_menu: Vec::new(),
        id: Some(id.to_string()),
        padding,
        radius: RadiusToken::None,
        background: None,
        border: None,
        max_width: None,
        clickable: false,
        accept_drops: true,
        child: Box::new(child),
    }
}

/// 空状态。
pub(crate) fn empty(title: impl Into<String>, description: impl Into<String>) -> ViewNode {
    ViewNode::Empty {
        title: title.into(),
        description: Some(description.into()),
    }
}

/// 提示条。
pub(crate) fn alert(
    title: impl Into<String>,
    description: Option<String>,
    tone: ColorToken,
) -> ViewNode {
    ViewNode::Alert {
        title: title.into(),
        description,
        tone,
    }
}

/// 分割线。
pub(crate) fn divider() -> ViewNode {
    ViewNode::Divider
}

/// 标签页。
pub(crate) fn tabs(id: &str, tabs: Vec<TabSpec>, selected: &str) -> ViewNode {
    ViewNode::Tabs {
        id: id.to_string(),
        tabs,
        selected: Some(selected.to_string()),
    }
}

/// 一个标签页描述。
pub(crate) fn tab(id: &str, label: &str) -> TabSpec {
    TabSpec {
        id: id.to_string(),
        label: label.to_string(),
        badge: None,
        closable: false,
        dirty: false,
    }
}

/// 下拉选择。
///
/// 调用方必须保证 `options` 非空且 `selected` 命中某一项 —— 宿主会拒绝空选项表
/// 与悬空的 `selected`。本函数只做兜底：选项为空时塞一个占位项。
pub(crate) fn select(
    id: &str,
    label: Option<&str>,
    options: Vec<ViewSelectOption>,
    selected: &str,
) -> ViewNode {
    // 宿主要求「至少一个选项」且 `value` 非空；空表时给一个占位项，
    // 而不是渲染出一个必然被拒绝的空 `Select`。
    let options = if options.is_empty() {
        vec![option("none", "—")]
    } else {
        options
    };
    let selected = options
        .iter()
        .find(|option| option.value == selected)
        .map(|option| option.value.clone())
        .unwrap_or_else(|| match options.first() {
            Some(option) => option.value.clone(),
            None => String::new(),
        });
    ViewNode::Select {
        id: id.to_string(),
        label: label.map(str::to_string),
        placeholder: None,
        options,
        selected: Some(selected),
        disabled: false,
    }
}

/// 折叠面板的一个条目。
pub(crate) fn accordion_item(
    id: &str,
    title: &str,
    expanded: bool,
    content: ViewNode,
) -> AccordionItem {
    AccordionItem {
        id: id.to_string(),
        title: title.to_string(),
        expanded,
        content: Box::new(content),
    }
}
