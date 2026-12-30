use std::collections::BTreeSet;

use cpui::{IconName, Sizing, Style, Ui};
use yunx_core::BookmarkItem;

use crate::app::{Tab, YunxApp};
use crate::bus::ToastKind;
use crate::theme::{
    card_style, dialog_header, empty_state, fmt_ts, page_header, platform_display,
};

/// #10：收藏过滤缓存——键=(收藏数据版本, 分类, 搜索词)，未变则整帧复用上次的
/// 分类集合与过滤结果（免每帧克隆全部收藏 + 双字段 to_ascii_lowercase）。
/// 行 Vec 采用「本帧借出、帧末归还」模式，渲染闭包内可自由 `&mut app`。
#[derive(Default)]
pub(crate) struct BmViewCache {
    built: bool,
    /// 行已借出未归还（异常路径漏还时下帧自动重建，自愈）
    leased: bool,
    key: (u64, String, String),
    /// 分类按钮集合（BTreeSet 语义：去重 + 字典序）
    pub(crate) cats: Vec<String>,
    pub(crate) rows: Vec<BookmarkItem>,
    /// 测试观测：缓存重建次数
    pub(crate) rebuilds: u32,
}

impl BmViewCache {
    pub(crate) fn clear(&mut self) {
        self.built = false;
        self.leased = false;
        self.key.1.clear();
        self.key.2.clear();
        self.cats.clear();
        self.cats.shrink_to_fit();
        self.rows.clear();
        self.rows.shrink_to_fit();
    }
}

/// #10：取本帧收藏渲染行（含分类按钮集合的轻量克隆）。
/// 键命中则零重建直接复用；帧末须 [`return_rows`] 归还。
pub(crate) fn take_rows(app: &mut YunxApp) -> (Vec<BookmarkItem>, Vec<String>) {
    let q = app.bm_search.trim().to_ascii_lowercase();
    let key = (app.bookmarks_version, app.bm_filter_cat.clone(), q.clone());
    let cache = &app.bm_view_cache;
    if !cache.built || cache.leased || cache.key != key {
        let cats: Vec<String> = app
            .bookmarks
            .iter()
            .map(|b| {
                if b.category.trim().is_empty() {
                    "默认".to_string()
                } else {
                    b.category.trim().to_string()
                }
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let filter_cat = app.bm_filter_cat.clone();
        let filtered: Vec<BookmarkItem> = app
            .bookmarks
            .iter()
            .filter(|b| {
                let bcat = if b.category.trim().is_empty() {
                    "默认"
                } else {
                    b.category.trim()
                };
                if !filter_cat.is_empty() && bcat != filter_cat {
                    return false;
                }
                q.is_empty()
                    || b.title.to_ascii_lowercase().contains(&q)
                    || b.link.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        let c = &mut app.bm_view_cache;
        c.cats = cats;
        c.rows = filtered;
        c.built = true;
        c.rebuilds += 1;
        app.bm_view_cache.key = key;
    }
    app.bm_view_cache.leased = true;
    let rows = std::mem::take(&mut app.bm_view_cache.rows);
    let cats = app.bm_view_cache.cats.clone();
    (rows, cats)
}

/// #10：归还本帧借出的收藏渲染行（O(1) 指针交接，无克隆）
pub(crate) fn return_rows(app: &mut YunxApp, rows: Vec<BookmarkItem>) {
    app.bm_view_cache.rows = rows;
    app.bm_view_cache.leased = false;
}

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    page_header(
        ui,
        "收藏夹",
        "整理常用网盘分享链接，按分类检索并一键跳转解析",
        |ui| {
            if ui.button("刷新").outline().icon(IconName::Refresh).clicked() {
                app.load_bookmarks();
            }
            if ui.button("添加收藏").primary().icon(IconName::Plus).clicked() {
                app.bm_new_link.clear();
                app.bm_new_title.clear();
                app.bm_new_pwd.clear();
                app.bm_new_cat.clear();
                ui.open_dialog("add_bookmark_modal");
            }
        },
    );

    let t = ui.theme();
    // #10：分类集合 + 过滤结果整帧缓存——键=(数据版本, 分类, 搜索词)未变则复用上次结果；
    // 行 Vec 本帧借出（列表闭包内可自由 &mut app），帧末归还
    let (filtered, cats) = take_rows(app);

    ui.scroll().w_fill().h_fill().p(24).gap(14).children(|ui| {
        // Filter card
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().gap(10).items_center().justify_between().children(|ui| {
                ui.flow().gap(6).children(|ui| {
                    let all_sel = app.bm_filter_cat.is_empty();
                    if ui
                        .button("全部")
                        .variant_if_selected(all_sel)
                        .small()
                        .clicked()
                    {
                        app.bm_filter_cat.clear();
                    }
                    for c in &cats {
                        let sel = app.bm_filter_cat == *c;
                        if ui.button(c).variant_if_selected(sel).small().clicked() {
                            app.bm_filter_cat = c.clone();
                        }
                    }
                });
                ui.container(Style::row().w(240)).children(|ui| {
                    let r = ui.text_input(&mut app.bm_search)
                        .placeholder("搜索标题或链接…")
                        .clearable()
                        .w_fill().response();
                    if r.focused() {
                        app.text_editing = true;
                    }
                });
            });
        });

        ui.container(card_style(&t)).children(|ui| {
            if filtered.is_empty() && !app.bookmarks.is_empty() {
                ui.column().w_fill().gap(10).items_center().children(|ui| {
                    empty_state(
                        ui,
                        IconName::Search,
                        "没有匹配的收藏条目",
                        "尝试更换分类或搜索词，或点击下方按钮清空筛选",
                    );
                    if ui.button("清空筛选").outline().small().clicked() {
                        app.bm_search.clear();
                        app.bm_filter_cat.clear();
                    }
                });
            } else if filtered.is_empty() {
                empty_state(
                    ui,
                    IconName::Bookmark,
                    "还没有收藏条目",
                    "可以在解析结果页点击「收藏」，或点击右上角手动添加",
                );
            } else {
                for (i, bm) in filtered.iter().enumerate() {
                    ui.key((bm.id, i), |ui| {
                        ui.row()
                            .w_fill()
                            .p(12)
                            .gap(12)
                            .items_center()
                            .justify_between()
                            .bg(t.muted.alpha(0.6))
                            .border(1, t.border)
                            .rounded(t.radius)
                            .children(|ui| {
                                ui.column().gap(4).w(Sizing::FILL).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.badge(platform_display(&bm.platform)).primary();
                                        if !bm.category.is_empty() {
                                            ui.badge(&bm.category);
                                        }
                                        ui.text(if bm.title.is_empty() {
                                            &bm.link
                                        } else {
                                            &bm.title
                                        })
                                        .font_semibold()
                                        .truncate();
                                    });
                                    ui.text(format!(
                                        "{}{}",
                                        bm.link,
                                        if bm.pwd.is_empty() {
                                            String::new()
                                        } else {
                                            format!("  ·  提取码 {}", bm.pwd)
                                        }
                                    ))
                                    .text_sm()
                                    .muted()
                                    .mono()
                                    .truncate();
                                    ui.text(fmt_ts(bm.create_time)).text_size(11).muted();
                                });
                                ui.row().gap(6).children(|ui| {
                                    if ui.button("复制").ghost().small().icon(IconName::Copy).clicked() {
                                        ui.copy_text(&bm.link);
                                        app.push_toast("链接已复制", ToastKind::Success);
                                    }
                                    if ui.button("去解析").primary().small().icon(IconName::ExternalLink).clicked() {
                                        app.resolve_input = bm.link.clone();
                                        app.resolve_pwd = bm.pwd.clone();
                                        app.active_tab = Tab::Resolve;
                                        app.submit_resolve();
                                    }
                                    if ui.button("删除").ghost().small().icon(IconName::Trash).clicked() {
                                        app.delete_bookmark(bm.id);
                                    }
                                });
                            });
                    });
                }
            }
        });
    });

    // #10：归还本帧借出的收藏渲染行（后续弹窗渲染可正常 &mut app）
    return_rows(app, filtered);

    ui.dialog("add_bookmark_modal").children(|ui| {
        dialog_header(ui, "添加收藏", "add_bookmark_modal");
        let r1 = ui.text_input(&mut app.bm_new_link)
            .placeholder("分享链接（必填）")
            .autofocus()
            .w_fill().response();
        if r1.focused() {
            app.text_editing = true;
        }
        let r2 = ui.text_input(&mut app.bm_new_title)
            .placeholder("标题（可选）")
            .w_fill().response();
        if r2.focused() {
            app.text_editing = true;
        }
        let mut r3_sub = false;
        let mut r4_sub = false;
        ui.row().w_fill().gap(8).children(|ui| {
            let r3 = ui.text_input(&mut app.bm_new_pwd)
                .placeholder("提取码（可选）")
                .w_fill().response();
            if r3.focused() {
                app.text_editing = true;
            }
            r3_sub = r3.submitted();
            let r4 = ui.text_input(&mut app.bm_new_cat)
                .placeholder("分类（如 电影 / 资料）")
                .w_fill().response();
            if r4.focused() {
                app.text_editing = true;
            }
            r4_sub = r4.submitted();
        });
        let mut submit_bm = (r1.submitted() || r2.submitted() || r3_sub || r4_sub)
            && !app.bm_new_link.trim().is_empty();
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("取消").outline().clicked() {
                ui.close_dialog("add_bookmark_modal");
            }
            if ui
                .button("保存")
                .primary()
                .disabled(app.bm_new_link.trim().is_empty())
                .clicked()
            {
                submit_bm = true;
            }
        });
        if submit_bm {
            app.add_bookmark_from_modal();
            ui.close_dialog("add_bookmark_modal");
        }
    });
}

trait ButtonSelExt {
    fn variant_if_selected(self, selected: bool) -> Self;
}

impl<'a> ButtonSelExt for cpui::Element<'_, 'a, cpui::Button> {
    fn variant_if_selected(self, selected: bool) -> Self {
        if selected { self.primary() } else { self.outline() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunx_core::BookmarkItem;

    fn demo_app_with_bookmarks() -> YunxApp {
        let mut app = YunxApp::base_empty();
        app.bookmarks = vec![
            BookmarkItem {
                id: 1,
                link: "https://pan.quark.cn/s/a".into(),
                title: "Movie Pack".into(),
                platform: "quark".into(),
                pwd: String::new(),
                category: "影视".into(),
                create_time: 1,
            },
            BookmarkItem {
                id: 2,
                link: "https://pan.baidu.com/s/b".into(),
                title: "Rust 书单".into(),
                platform: "baidu".into(),
                pwd: String::new(),
                category: "学习".into(),
                create_time: 2,
            },
            BookmarkItem {
                id: 3,
                link: "https://example.com/no-cat".into(),
                title: "无分类条目".into(),
                platform: String::new(),
                pwd: String::new(),
                category: "  ".into(),
                create_time: 3,
            },
        ];
        app
    }

    /// #10：同键两次构建零重算
    #[test]
    fn same_key_reuses_cache_without_rebuild() {
        let mut app = demo_app_with_bookmarks();
        let (rows, cats) = take_rows(&mut app);
        assert_eq!(app.bm_view_cache.rebuilds, 1);
        assert_eq!(rows.len(), 3);
        // 空白分类归「默认」；BTreeSet 字典序（学 < 影 < 默）
        assert_eq!(cats, vec!["学习".to_string(), "影视".to_string(), "默认".to_string()]);
        return_rows(&mut app, rows);

        let (rows2, cats2) = take_rows(&mut app);
        assert_eq!(app.bm_view_cache.rebuilds, 1, "键未变化不应重建");
        assert_eq!(rows2.len(), 3);
        assert_eq!(cats2.len(), cats.len());
        return_rows(&mut app, rows2);
    }

    /// #10：数据版本 / 分类 / 搜索词变化后重建
    #[test]
    fn version_category_or_search_change_triggers_rebuild() {
        let mut app = demo_app_with_bookmarks();
        let (rows, _) = take_rows(&mut app);
        return_rows(&mut app, rows);
        // 数据版本变化（模拟 BookmarksLoaded 替换列表）
        app.bookmarks_version += 1;
        let (rows2, _) = take_rows(&mut app);
        assert_eq!(app.bm_view_cache.rebuilds, 2, "数据版本变化后应重建");
        return_rows(&mut app, rows2);
        // 分类过滤
        app.bm_filter_cat = "影视".into();
        let (rows3, _) = take_rows(&mut app);
        assert_eq!(app.bm_view_cache.rebuilds, 3, "分类变化后应重建");
        assert_eq!(rows3.len(), 1, "分类过滤应只留「影视」");
        return_rows(&mut app, rows3);
        // 搜索词（标题大小写不敏感 + 链接子串）
        app.bm_filter_cat.clear();
        app.bm_search = "rust".into();
        let (rows4, _) = take_rows(&mut app);
        assert_eq!(app.bm_view_cache.rebuilds, 4, "搜索词变化后应重建");
        assert_eq!(rows4.len(), 1);
        assert_eq!(rows4[0].title, "Rust 书单");
        return_rows(&mut app, rows4);
    }
}
