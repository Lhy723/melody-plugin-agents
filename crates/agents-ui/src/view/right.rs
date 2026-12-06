//! 右抽屉：文件树与仓库面板。
//!
//! 右抽屉宽度只有内容区的 28%（1440 下约 320px），所以这里一律用「树 + 表格 +
//! 一行小按钮」的窄版式，不放大卡片。

use agents_protocol::{Spacing, ViewNode};

use super::*;

fn file_context_menu(has_selection: bool) -> Vec<agents_protocol::host_api::ContextMenuItem> {
    let item =
        |id: &str, label: &str, needs_selection: bool| agents_protocol::host_api::ContextMenuItem {
            id: id.to_string(),
            label: label.to_string(),
            disabled: needs_selection && !has_selection,
        };
    vec![
        item(CONTEXT_COPY_PATH, "复制路径", true),
        item(CONTEXT_REVEAL, "在访达中显示", true),
        item(CONTEXT_NEW_FILE, "新建文件", false),
        item(CONTEXT_NEW_DIR, "新建目录", false),
        item(CONTEXT_RENAME, "重命名", true),
        item(CONTEXT_MOVE, "移动到目录", true),
        item(CONTEXT_DELETE, "删除", true),
    ]
}

impl AgentsView {
    /// 文件页：过滤框 + 文件树。
    pub(crate) fn build_files_pane(&self) -> ViewNode {
        // 文件区也能把「当前文件」弹成独立窗（双屏对代码时，对话窗留在主屏）。
        let mut header = vec![
            muted_text("文件"),
            ViewNode::Spacer,
            icon_button(RIGHT_FILE_NEW, "file-plus", "新建文件"),
            icon_button(RIGHT_FILE_NEW_DIR, "folder-plus", "新建目录"),
            icon_button(RIGHT_FILES_REFRESH, "refresh-cw", "重新扫描文件树"),
        ];
        header.extend(self.window_controls_with(
            &WindowContent::Editor,
            (FILES_POPOUT, FILES_FLOAT, FILES_RECALL),
        ));
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    RIGHT_FILES_HEADER,
                    Spacing::Xs,
                    hstack_gap(Spacing::Xs, header),
                ),
                boxed(
                    RIGHT_FILE_FILTER_ROW,
                    Spacing::Xs,
                    ViewNode::Input {
                        id: RIGHT_FILE_FILTER.to_string(),
                        value: self.file_filter.clone(),
                        label: None,
                        placeholder: Some("过滤文件".to_string()),
                        secret: false,
                    },
                ),
                fill_box(Spacing::None, self.build_files_body()),
            ],
        )
    }

    /// 文件面板主体（带 id 的容器）。
    ///
    /// 过滤输入非空时优先展示服务端搜索结果（覆盖未展开的深层目录）；结果
    /// 还没回来就先对已加载的树做本地收窄，保证输入即时生效。
    pub(crate) fn build_files_body(&self) -> ViewNode {
        let query = self.file_filter.trim();
        let nodes = if !query.is_empty() {
            match &self.file_search_results {
                Some(nodes) => nodes.clone(),
                None => filter_file_nodes(&self.file_tree_source, query),
            }
        } else {
            self.file_tree_source.clone()
        };
        let body = if nodes.is_empty() {
            if query.is_empty() {
                empty("没有文件", "工作区还没扫描，或过滤条件太严")
            } else {
                empty(
                    "没有匹配的文件",
                    "换一个文件名片段试试；搜索会跳过 .git / node_modules / target",
                )
            }
        } else {
            let mut used = std::collections::BTreeSet::new();
            let mut paths = std::collections::BTreeMap::new();
            let expanded = self.file_expanded.clone();
            let tree = build_file_nodes(&nodes, &mut used, &mut paths, &expanded);
            ViewNode::Tree {
                id: RIGHT_FILE_TREE.to_string(),
                nodes: tree,
                selected: self.file_selected.clone(),
            }
        };
        // 右键菜单挂在容器上：文件树节点本身不支持 `context_menu`，但容器可以。
        // 菜单项的动作按「当前选中的文件」解析（见 `on_context_menu`）。
        ViewNode::Box {
            width: None,
            max_height: None,
            fill: true,
            id: Some(RIGHT_FILES_BODY.to_string()),
            padding: Spacing::None,
            radius: agents_protocol::RadiusToken::None,
            background: None,
            border: None,
            max_width: None,
            clickable: false,
            accept_drops: true,
            context_menu: file_context_menu(self.file_selected.is_some()),
            child: Box::new(scroll_fill(body)),
        }
    }

    /// 仓库页：议题 / 拉取请求 / 检查。
    pub(crate) fn build_repo_pane(&self) -> ViewNode {
        vstack_fill(
            Spacing::None,
            vec![
                boxed(
                    RIGHT_REPO_HEADER,
                    Spacing::Xs,
                    hstack_gap(
                        Spacing::Xs,
                        vec![
                            muted_text("仓库"),
                            ViewNode::Spacer,
                            icon_button(REPO_REFRESH, "refresh-cw", "刷新分支与提交"),
                            icon_button(REPO_NEW_ISSUE, "circle-plus", "新建议题"),
                        ],
                    ),
                ),
                fill_box(Spacing::None, self.build_repo_body()),
            ],
        )
    }

    /// 仓库面板主体（带 id 的容器）。
    pub(crate) fn build_repo_body(&self) -> ViewNode {
        // 右栏「仓库」就是完整仓库页：分支、提交、议题、PR、检查与分页都在这里，
        // 中间区不再重复一份。
        boxed(REPO_BODY, Spacing::None, self.build_repo_page_body())
    }
}
