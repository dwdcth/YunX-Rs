use std::collections::BTreeSet;

use cpui::{IconName, Sizing, Style, Ui};

use crate::app::{Tab, YunxApp};
use crate::theme::{card_style, empty_state, fmt_ts, page_header, platform_display};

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
    let cats: BTreeSet<String> = app
        .bookmarks
        .iter()
        .map(|b| {
            if b.category.trim().is_empty() {
                "默认".to_string()
            } else {
                b.category.trim().to_string()
            }
        })
        .collect();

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

        let q = app.bm_search.trim().to_ascii_lowercase();
        let filtered: Vec<_> = app
            .bookmarks
            .iter()
            .filter(|b| {
                let bcat = if b.category.trim().is_empty() {
                    "默认"
                } else {
                    b.category.trim()
                };
                if !app.bm_filter_cat.is_empty() && bcat != app.bm_filter_cat {
                    return false;
                }
                q.is_empty()
                    || b.title.to_ascii_lowercase().contains(&q)
                    || b.link.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect();

        ui.container(card_style(&t)).children(|ui| {
            if filtered.is_empty() {
                empty_state(
                    ui,
                    IconName::Bookmark,
                    "还没有收藏条目",
                    "可以在解析结果页点击「收藏」，或点击右上角手动添加",
                );
            } else {
                for (i, bm) in filtered.into_iter().enumerate() {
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

    ui.dialog("add_bookmark_modal").title("添加收藏").children(|ui| {
        let r = ui.text_input(&mut app.bm_new_link)
            .placeholder("分享链接（必填）")
            .w_fill().response();
        if r.focused() {
            app.text_editing = true;
        }
        let r = ui.text_input(&mut app.bm_new_title)
            .placeholder("标题（可选）")
            .w_fill().response();
        if r.focused() {
            app.text_editing = true;
        }
        ui.row().w_fill().gap(8).children(|ui| {
            let r = ui.text_input(&mut app.bm_new_pwd)
                .placeholder("提取码（可选）")
                .w_fill().response();
            if r.focused() {
                app.text_editing = true;
            }
            let r = ui.text_input(&mut app.bm_new_cat)
                .placeholder("分类（如 电影 / 资料）")
                .w_fill().response();
            if r.focused() {
                app.text_editing = true;
            }
        });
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
                app.add_bookmark_from_modal();
                ui.close_dialog("add_bookmark_modal");
            }
        });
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
