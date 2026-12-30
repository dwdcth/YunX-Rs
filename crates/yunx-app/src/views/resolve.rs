use cpui::{Align, IconName, Key, Shortcut, Sizing, Sort, SortDirection, Style, TableColumn, Tone, Ui};
use yunx_core::ShareFile;
use yunx_core::cloud::{FileSortDir, FileSortField, compare_file_entry, normalize_modify_time};
use yunx_downloadd::IfExists;

use crate::app::{PendingNormalSubmit, YunxApp};
use crate::bus::{AppMsg, ToastKind};
use crate::theme::{
    card_style, dialog_header, empty_state, fmt_bytes, fmt_ts, page_header, platform_display,
};
use crate::views::drive::{COL_MTIME, COL_SIZE, apply_header_sort_click};

fn share_sort_spec(sort: Option<Sort>) -> (FileSortField, FileSortDir) {
    let Some(s) = sort else {
        return (FileSortField::Name, FileSortDir::Asc);
    };
    let field = match s.column {
        COL_SIZE => FileSortField::Size,
        COL_MTIME => FileSortField::ModifyTime,
        _ => FileSortField::Name,
    };
    let dir = match s.direction {
        SortDirection::Ascending => FileSortDir::Asc,
        SortDirection::Descending => FileSortDir::Desc,
    };
    (field, dir)
}

/// 分享解析结果过滤与排序缓存——键=(数据版本, 筛选词, 排序状态)，
/// 与 DriveViewCache 对称，保留原下标 orig_i 供 share_selected 精确勾选。
#[derive(Default)]
pub(crate) struct ShareViewCache {
    built: bool,
    leased: bool,
    key: (u64, String, Option<Sort>),
    pub(crate) rows: Vec<(usize, ShareFile, String)>,
    pub(crate) rebuilds: u32,
}

impl ShareViewCache {
    pub(crate) fn clear(&mut self) {
        self.built = false;
        self.leased = false;
        self.key.1.clear();
        self.rows.clear();
        self.rows.shrink_to_fit();
    }
}

pub(crate) fn take_share_rows(app: &mut YunxApp) -> Vec<(usize, ShareFile, String)> {
    let filter = app.share_filter.trim().to_ascii_lowercase();
    let sort = app.share_sort;
    let key = (app.share_files_version, filter.clone(), sort);
    let cache = &app.share_view_cache;
    if !cache.built || cache.leased || cache.key != key {
        let (field, dir) = share_sort_spec(sort);
        let mut keyed: Vec<(usize, ShareFile, String)> = app
            .share_files
            .iter()
            .enumerate()
            .filter(|(_, f)| filter.is_empty() || f.fname.to_ascii_lowercase().contains(&filter))
            .map(|(i, f)| (i, f.clone(), normalize_modify_time(&f.modify_time)))
            .collect();
        keyed.sort_by(|a, b| {
            compare_file_entry(
                a.1.isdir, &a.1.fname, a.1.fsize, &a.2,
                b.1.isdir, &b.1.fname, b.1.fsize, &b.2,
                field, dir,
            )
        });
        let c = &mut app.share_view_cache;
        c.rows = keyed;
        c.built = true;
        c.rebuilds += 1;
        app.share_view_cache.key = key;
    }
    app.share_view_cache.leased = true;
    std::mem::take(&mut app.share_view_cache.rows)
}

pub(crate) fn return_share_rows(app: &mut YunxApp, rows: Vec<(usize, ShareFile, String)>) {
    app.share_view_cache.rows = rows;
    app.share_view_cache.leased = false;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputRoute {
    Empty,
    Share,
    Video,
    P2pOrDirect,
    HttpDirect,
    Github,
    Plugin(String),
}

/// #10：解析输入识别缓存——键=(输入文本, 插件列表版本)，未变则复用上次
/// detect_route 结果（免每帧 to_ascii_lowercase + 插件 glob 匹配 + 域名探测）
#[derive(Default)]
pub(crate) struct RouteCache {
    built: bool,
    key: (String, u64),
    pub(crate) route: Option<InputRoute>,
    /// 测试观测：缓存重建（重识别）次数
    pub(crate) rebuilds: u32,
}

impl RouteCache {
    pub(crate) fn clear(&mut self) {
        self.built = false;
        self.key.0.clear();
        self.key.1 = 0;
        self.route = None;
    }
}

/// #10：取当前输入识别路由（键命中则零重算）
pub(crate) fn cached_route(app: &mut YunxApp) -> InputRoute {
    let hit = {
        let c = &app.resolve_route_cache;
        c.built && c.key.0 == app.resolve_input && c.key.1 == app.plugins_version
    };
    if !hit {
        let route = detect_route(app);
        let key = (app.resolve_input.clone(), app.plugins_version);
        let c = &mut app.resolve_route_cache;
        c.route = Some(route);
        c.key = key;
        c.built = true;
        c.rebuilds += 1;
    }
    app.resolve_route_cache
        .route
        .clone()
        .unwrap_or(InputRoute::Empty)
}

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let busy = app.busy;
    let route = cached_route(app);

    page_header(
        ui,
        "解析中心",
        "统一识别网盘分享、视频链接、磁力 / BT / FTP、GitHub Release 与解析插件",
        |ui| {
            if ui.button("历史记录").outline().icon(IconName::History).clicked() {
                app.load_history();
                ui.open_dialog("history_modal");
            }
            if ui.button("打开视频解析").ghost().icon(IconName::Film).clicked() {
                app.active_tab = crate::app::Tab::Video;
            }
        },
    );

    let t = ui.theme();
    let accent = t.accent;
    let surface = t.surface;
    let border = t.border;
    let muted_fg = t.muted_foreground;

    ui.scroll().w_fill().h_fill().p(24).gap(16).children(|ui| {
        // 剪贴板提示条已全局化到 app.rs 主内容区顶部（所有页面统一，避免双条）

        // Omni-input hero card
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Search).size(16).text_color(accent);
                    ui.text("智能链接输入").font_semibold();
                });
                let (label, tone) = match &route {
                    InputRoute::Empty => ("等待输入链接", Tone::Neutral),
                    InputRoute::Share => ("已识别：网盘分享", Tone::Accent),
                    InputRoute::Video => ("已识别：视频平台", Tone::Success),
                    InputRoute::P2pOrDirect => ("已识别：磁力 / FTP / SFTP / 专用链", Tone::Warning),
                    InputRoute::HttpDirect => ("已识别：HTTP 直链（直接下载）", Tone::Warning),
                    InputRoute::Github => ("已识别：GitHub Release", Tone::Accent),
                    InputRoute::Plugin(name) => (
                        if name.is_empty() {
                            "已识别：解析插件"
                        } else {
                            "已匹配插件"
                        },
                        Tone::Success,
                    ),
                };
                ui.badge(label).tone(tone);
            });

            let r = ui
                .text_input(&mut app.resolve_input)
                .placeholder("粘贴夸克/UC/百度/139/123/115/光鸭/蓝奏/迅雷分享文本，或 B站/抖音/小红书、magnet:?、ftp://、GitHub、HTTP 直链…")
                .multiline(3)
                .max_rows(5)
                .w_fill()
                .response();
            if r.focused() {
                // #16：上报文本输入聚焦，Esc 隐藏到托盘判定让位
                app.text_editing = true;
            }
            if r.submitted() {
                app.submit_resolve();
            }
            if !busy
                && !app.resolve_input.trim().is_empty()
                && ui.shortcut_pressed(Shortcut::command(Key::Enter))
            {
                app.submit_resolve();
            }

            ui.row().w_fill().gap(10).items_center().justify_between().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.container(Style::row().w(160)).children(|ui| {
                        let rp = ui
                            .text_input(&mut app.resolve_pwd)
                            .placeholder("提取码（可选）")
                            .clearable()
                            .w_fill()
                            .response();
                        if rp.focused() {
                            app.text_editing = true;
                        }
                        if rp.submitted() {
                            app.submit_resolve();
                        }
                    });
                    if matches!(route, InputRoute::Plugin(_))
                        && let InputRoute::Plugin(ref pname) = route
                    {
                        ui.text(format!("匹配插件：{pname}")).text_sm().muted();
                    }
                    if app.magnet_resolving {
                        ui.spinner();
                        ui.text("正在后台解析磁力元数据…").text_sm().muted();
                    }
                });
                ui.row().gap(8).items_center().children(|ui| {
                    if ui
                        .button("粘贴并解析")
                        .outline()
                        .icon(IconName::Link)
                        .disabled(busy)
                        .clicked()
                    {
                        if let Some(text) = ui.clipboard_text()
                            && !text.trim().is_empty()
                        {
                            app.resolve_input = text.trim().to_string();
                            app.resolve_pwd.clear();
                            app.submit_resolve();
                        } else {
                            app.push_toast("剪贴板为空", ToastKind::Warning);
                        }
                    }
                    if !app.resolve_input.is_empty()
                        && ui.button("清空").ghost().clicked()
                    {
                        app.resolve_input.clear();
                        app.resolve_pwd.clear();
                        app.share_detail = None;
                        app.share_crumbs.clear();
                        app.share_selected.clear();
                        app.share_filter.clear();
                        app.github_result = None;
                        app.plugin_result = None;
                    }
                    if ui
                        .button(if busy { "解析中…" } else { "开始解析" })
                        .primary()
                        .icon(IconName::Zap)
                        .disabled(busy || app.resolve_input.trim().is_empty())
                        .clicked()
                    {
                        app.submit_resolve();
                    }
                });
            });

            // Quick capability chips
            ui.flow().gap(6).children(|ui| {
                for chip in [
                    "夸克 / UC",
                    "百度网盘",
                    "迅雷 / 115 / 123 / 139",
                    "蓝奏 / 光鸭",
                    "B站 / 抖音 / 小红书",
                    "magnet / FTP / FTPS / SFTP / 迅雷链",
                    "GitHub Release",
                    "UserScript 插件",
                ] {
                    ui.container(
                        Style::row()
                            .px(9)
                            .py(3)
                            .bg(t.muted)
                            .rounded(999),
                    )
                    .children(|ui| {
                        ui.text(chip).text_size(11).muted();
                    });
                }
            });
        });

        // Share resolve results
        if let Some(detail) = app.share_detail.clone() {
            ui.container(card_style(&t)).children(|ui| {
                // 提前取出本帧分享缓存行，供全选/计数/筛选与排序表复用；本分支末尾统一归还
                let filtered = take_share_rows(app);
                let total_count = app.share_files.len();
                let shown_count = filtered.len();
                let has_filter = !app.share_filter.trim().is_empty();
                let all_visible_selected = shown_count > 0
                    && filtered
                        .iter()
                        .all(|(orig_i, _, _)| app.share_selected.contains(orig_i));

                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge(platform_display(&detail.platform)).primary();
                        ui.text(if detail.title.is_empty() {
                            &detail.share_id
                        } else {
                            &detail.title
                        })
                        .font_semibold()
                        .truncate();
                        if detail.guest {
                            ui.badge("免登录预览");
                        }
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui.button("收藏").outline().small().icon(IconName::Star).clicked() {
                            app.bookmark_current_share(&detail);
                        }
                        if shown_count > 0
                            && ui
                                .button(if all_visible_selected {
                                    "取消全选"
                                } else {
                                    "全选"
                                })
                                .ghost()
                                .small()
                                .clicked()
                        {
                            if all_visible_selected {
                                for (orig_i, _, _) in &filtered {
                                    app.share_selected.remove(orig_i);
                                }
                            } else {
                                for (orig_i, _, _) in &filtered {
                                    app.share_selected.insert(*orig_i);
                                }
                            }
                        }
                        let sel_count = app.share_selected.len();
                        if sel_count > 0 {
                            if ui
                                .button(format!("下载选中 ({sel_count})"))
                                .primary()
                                .small()
                                .icon(IconName::Download)
                                .clicked()
                            {
                                app.download_selected_share_files();
                            }
                            if ui
                                .button("转存到网盘")
                                .outline()
                                .small()
                                .icon(IconName::Upload)
                                .clicked()
                            {
                                app.open_dir_picker_for_share(&detail.platform);
                                ui.open_dialog("dir_picker_modal");
                            }
                        }
                    });
                });

                // Breadcrumbs + filter + item count
                ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                    let mut jump_to: Option<usize> = None;
                    ui.row().gap(6).items_center().children(|ui| {
                        if !app.share_crumbs.is_empty()
                            && ui
                                .button("上级")
                                .outline()
                                .small()
                                .icon(IconName::ArrowUp)
                                .clicked()
                        {
                            jump_to = Some(app.share_crumbs.len() - 1);
                        }
                        ui.breadcrumb().children(|b| {
                            if b.item("根目录").icon(IconName::Home).clicked() {
                                jump_to = Some(0);
                            }
                            for (idx, (_, name)) in app.share_crumbs.iter().enumerate() {
                                if idx + 1 == app.share_crumbs.len() {
                                    b.current(name);
                                } else if b.item(name).clicked() {
                                    jump_to = Some(idx + 1);
                                }
                            }
                        });
                    });
                    if let Some(depth) = jump_to {
                        app.navigate_share_crumb(depth);
                    }
                    if total_count > 0 {
                        let summary = if has_filter {
                            format!("命中 {shown_count} / {total_count} 项")
                        } else {
                            format!("共 {total_count} 项")
                        };
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text(summary).text_size(12).muted();
                            ui.container(Style::row().w(180)).children(|ui| {
                                let rf = ui
                                    .text_input(&mut app.share_filter)
                                    .placeholder("筛选当前列表…")
                                    .clearable()
                                    .w_fill()
                                    .response();
                                if rf.focused() {
                                    app.text_editing = true;
                                }
                            });
                        });
                    }
                });

                if filtered.is_empty() && !app.share_files.is_empty() {
                    ui.column().w_fill().gap(10).items_center().children(|ui| {
                        empty_state(
                            ui,
                            IconName::Search,
                            "没有匹配筛选的文件",
                            "尝试更换关键词，或点击下方按钮清空筛选",
                        );
                        if ui.button("清空筛选").outline().small().clicked() {
                            app.share_filter.clear();
                        }
                    });
                } else if app.share_files.is_empty() {
                    empty_state(ui, IconName::Folder, "目录为空", "当前分享目录下没有文件");
                } else {
                    let cols = [
                        TableColumn::new("选").w(44),
                        TableColumn::new("文件名").w_fill().sortable(),
                        TableColumn::new("大小").w(104).align(Align::End).sortable(),
                        TableColumn::new("修改时间").w(160).sortable(),
                        TableColumn::new("操作").w(180).align(Align::End),
                    ];
                    let table_h = ((filtered.len() as f32) * t.row_height + 40.0).clamp(180.0, 420.0);
                    let mut enter_dir: Option<ShareFile> = None;
                    let mut dl_file: Option<ShareFile> = None;
                    let mut dl_folder: Option<ShareFile> = None;
                    let mut link_file: Option<ShareFile> = None;
                    let prev_sort = app.share_sort;
                    app.share_table_selected = app
                        .share_table_selected
                        .filter(|&i| i < filtered.len());
                    let table_resp = ui
                        .table(&cols, filtered.len())
                        .h(table_h)
                        .row_height(t.row_height)
                        .selected(&mut app.share_table_selected)
                        .sort(&mut app.share_sort)
                        .show(|row, idx| {
                            let (orig_i, f, mtime) = &filtered[idx];
                            let mut checked = app.share_selected.contains(orig_i);
                            row.cell(|ui| {
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked {
                                        app.share_selected.insert(*orig_i);
                                    } else {
                                        app.share_selected.remove(orig_i);
                                    }
                                }
                            });
                            row.cell(|ui| {
                                ui.row().gap(6).items_center().w_fill().children(|ui| {
                                    ui.icon(if f.isdir {
                                        IconName::Folder
                                    } else {
                                        IconName::File
                                    })
                                    .size(15)
                                    .text_color(if f.isdir { accent } else { muted_fg });
                                    if f.isdir {
                                        if ui.button(&f.fname).link().small().clicked() {
                                            enter_dir = Some(f.clone());
                                        }
                                    } else {
                                        ui.text(&f.fname).text_sm().truncate();
                                    }
                                });
                            });
                            row.cell(|ui| {
                                ui.text(if f.isdir {
                                    "文件夹".to_string()
                                } else {
                                    fmt_bytes(f.fsize)
                                })
                                .text_sm()
                                .muted()
                                .mono();
                            });
                            row.cell(|ui| {
                                ui.text(if mtime.is_empty() {
                                    "—".to_string()
                                } else {
                                    mtime.clone()
                                })
                                .text_sm()
                                .muted()
                                .truncate();
                            });
                            row.cell(|ui| {
                                ui.row().gap(4).items_center().children(|ui| {
                                    if f.isdir {
                                        if ui.button("整夹下载").outline().small().clicked() {
                                            dl_folder = Some(f.clone());
                                        }
                                    } else {
                                        if ui.button("下载").primary().small().clicked() {
                                            dl_file = Some(f.clone());
                                        }
                                        if ui.button("直链").ghost().small().clicked() {
                                            link_file = Some(f.clone());
                                        }
                                    }
                                });
                            });
                        });
                    if table_resp.sort_changed() {
                        app.share_sort = Some(apply_header_sort_click(prev_sort, app.share_sort));
                        app.share_table_selected = None;
                    }
                    if enter_dir.is_none()
                        && dl_file.is_none()
                        && dl_folder.is_none()
                        && link_file.is_none()
                        && let Some(display_idx) = table_resp.activated()
                        && let Some((orig_i, f, _)) = filtered.get(display_idx)
                    {
                        if f.isdir {
                            enter_dir = Some(f.clone());
                        } else if !app.share_selected.insert(*orig_i) {
                            app.share_selected.remove(orig_i);
                        }
                    }
                    if let Some(dir) = enter_dir {
                        app.open_share_subdir(dir);
                    }
                    if let Some(f) = dl_file {
                        app.download_share_file(f);
                    }
                    if let Some(f) = dl_folder {
                        app.download_share_folder(f);
                    }
                    if let Some(f) = link_file {
                        app.fetch_share_direct_link(f);
                        ui.open_dialog("direct_link_modal");
                    }
                }
                return_share_rows(app, filtered);
            });
        } else if busy && app.github_result.is_none() && app.plugin_result.is_none() {
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().py(40).justify_center().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在解析链接…").muted();
                });
            });
        } else if let Some(gh) = app.github_result.clone() {
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge("GitHub").primary();
                        ui.text(format!("{}  {}", gh.repo, gh.tag)).font_semibold();
                    });
                    ui.text(format!("{} 个发布资产", gh.assets.len())).text_sm().muted();
                });
                if gh.assets.is_empty() {
                    empty_state(ui, IconName::Code, "无发布文件", "该 Release 暂无可下载资产");
                } else {
                    for (idx, asset) in gh.assets.iter().enumerate() {
                        let a_clone = asset.clone();
                        ui.key(idx, |ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(8)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius)
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        ui.text(&a_clone.name).font_medium().truncate();
                                        ui.text(fmt_bytes(a_clone.size)).text_sm().muted().mono();
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        if ui.button("复制链接").ghost().small().clicked() {
                                            ui.copy_text(&a_clone.url);
                                            app.push_toast("已复制资产链接", ToastKind::Success);
                                        }
                                        if ui.button("下载").primary().small().icon(IconName::Download).clicked() {
                                            app.download_github_asset(a_clone);
                                        }
                                    });
                                });
                        });
                    }
                }
            });
        } else if let Some((pname, pres)) = app.plugin_result.clone() {
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge(&pname).success();
                        ui.text(if pres.title.is_empty() {
                            "插件解析结果"
                        } else {
                            &pres.title
                        })
                        .font_semibold()
                        .truncate();
                    });
                    ui.text(format!("{} 条资源", pres.links.len())).text_sm().muted();
                });
                if pres.links.is_empty() {
                    empty_state(ui, IconName::Plug, "未提取到链接", "该页面没有符合条件的磁力或 FTP 链接");
                } else {
                    for (idx, link) in pres.links.iter().enumerate() {
                        let l_url = link.url.clone();
                        let l_name = if link.name.is_empty() {
                            l_url.clone()
                        } else {
                            link.name.clone()
                        };
                        let l_size = link.size.clone();
                        ui.key(idx, |ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(8)
                                .gap(10)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius)
                                .children(|ui| {
                                    ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                        ui.text(&l_name).font_medium().truncate();
                                        ui.text(if l_size.is_empty() {
                                            l_url.clone()
                                        } else {
                                            format!("{l_size} · {l_url}")
                                        })
                                        .text_sm()
                                        .muted()
                                        .mono()
                                        .truncate();
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        if ui.button("复制").ghost().small().clicked() {
                                            ui.copy_text(&l_url);
                                            app.push_toast("已复制链接", ToastKind::Success);
                                        }
                                        if ui.button("下载").primary().small().icon(IconName::Download).clicked() {
                                            app.submit_normal_download(l_url, String::new(), IfExists::Ask);
                                        }
                                    });
                                });
                        });
                    }
                }
            });
        } else {
            // Clean welcome / empty state card with recent history preview
            ui.container(
                Style::column()
                    .w_fill()
                    .p(20)
                    .gap(12)
                    .bg(surface)
                    .border(1, border)
                    .rounded(t.radius_lg),
            )
            .children(|ui| {
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.text("最近解析").font_semibold();
                    if !app.history.is_empty()
                        && ui.button("查看全部").link().small().clicked()
                    {
                        ui.open_dialog("history_modal");
                    }
                });
                if app.history.is_empty() {
                    empty_state(
                        ui,
                        IconName::Link,
                        "输入任意链接开始解析",
                        "支持直接粘贴整段分享口令（自动提取链接和提取码）",
                    );
                } else {
                    let recent: Vec<_> = app.history.iter().take(6).cloned().collect();
                    for (idx, hc) in recent.into_iter().enumerate() {
                        ui.key(idx, |ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(8)
                                .gap(10)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius)
                                .children(|ui| {
                                    ui.row().gap(8).items_center().w(Sizing::FILL).children(|ui| {
                                        ui.badge(platform_display(&hc.platform));
                                        ui.column().gap(1).w(Sizing::FILL).children(|ui| {
                                            ui.text(if hc.title.is_empty() {
                                                &hc.url
                                            } else {
                                                &hc.title
                                            })
                                            .text_sm()
                                            .font_medium()
                                            .truncate();
                                            ui.text(format!(
                                                "{}  {}",
                                                fmt_ts(hc.create_time),
                                                if hc.pwd.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!("提取码: {}", hc.pwd)
                                                }
                                            ))
                                            .text_size(11)
                                            .muted();
                                        });
                                    });
                                    if ui.button("再次解析").outline().small().clicked() {
                                        app.resolve_input = hc.url;
                                        app.resolve_pwd = hc.pwd;
                                        app.submit_resolve();
                                    }
                                });
                        });
                    }
                }
            });
        }
    });

    // History sheet (use ui.sheet to avoid 512px fixed ui.dialog clipping)
    ui.sheet("history_modal").size(620.0).children(|ui| {
        dialog_header(ui, "解析历史", "history_modal");
        ui.text("点击可快速填入并重新解析").text_sm().muted();
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.text(format!("共 {} 条记录", app.history.len())).text_sm().muted();
            if !app.history.is_empty()
                && ui.button("清空历史").danger().small().clicked()
            {
                app.clear_history();
            }
        });
        ui.scroll().w_fill().h_fill().gap(6).children(|ui| {
            if app.history.is_empty() {
                empty_state(ui, IconName::History, "暂无历史记录", "");
            } else {
                let items = app.history.clone();
                for (idx, h) in items.into_iter().enumerate() {
                    ui.key(idx, |ui| {
                        ui.row()
                            .w_fill()
                            .p(10)
                            .gap(8)
                            .items_center()
                            .justify_between()
                            .bg(t.muted)
                            .rounded(t.radius)
                            .children(|ui| {
                                ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.badge(platform_display(&h.platform));
                                        ui.text(if h.title.is_empty() { &h.url } else { &h.title })
                                            .text_sm()
                                            .font_medium()
                                            .truncate();
                                    });
                                    ui.text(&h.url).text_size(11).muted().mono().truncate();
                                });
                                ui.row().gap(4).children(|ui| {
                                    if ui.button("解析").primary().small().clicked() {
                                        app.resolve_input = h.url.clone();
                                        app.resolve_pwd = h.pwd.clone();
                                        ui.close_dialog("history_modal");
                                        app.submit_resolve();
                                    }
                                    if ui.button("删除").ghost().small().clicked() {
                                        app.delete_history(h.id);
                                    }
                                });
                            });
                    });
                }
            }
        });
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("关闭").outline().clicked() {
                ui.close_dialog("history_modal");
            }
        });
    });

    // Direct link modal
    ui.dialog("direct_link_modal").children(|ui| {
        if dialog_header(ui, "直链信息", "direct_link_modal") {
            app.direct_link_result = None;
        }
        ui.text("可复制直链地址或使用系统浏览器打开").text_sm().muted();
        ui.column().w_fill().gap(10).children(|ui| {
            if let Some(res) = app.direct_link_result.clone() {
                let mut url_val = res.url.clone();
                ui.text(format!("文件名：{}", res.filename)).font_medium();
                ui.text(format!("大小：{}", fmt_bytes(res.size))).text_sm().muted();
                ui.text_input(&mut url_val).read_only().multiline(3).w_fill();
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("复制直链").primary().icon(IconName::Copy).clicked() {
                        ui.copy_text(&res.url);
                        app.push_toast("直链已复制", ToastKind::Success);
                    }
                    if ui.button("关闭").outline().clicked() {
                        app.direct_link_result = None;
                        ui.close_dialog("direct_link_modal");
                    }
                });
            } else {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在获取直链…").muted();
                });
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("关闭").outline().clicked() {
                        ui.close_dialog("direct_link_modal");
                    }
                });
            }
        });
    });
    if ui.dialog_dismissed("direct_link_modal") {
        app.direct_link_result = None;
    }

    // Magnet 2-step file picker modal
    if app.show_magnet_modal {
        app.show_magnet_modal = false;
        ui.open_dialog("magnet_picker_modal");
    }
    ui.dialog("magnet_picker_modal").children(|ui| {
        dialog_header(ui, "磁力文件选择", "magnet_picker_modal");
        ui.text("已解析种子元数据，勾选要下载的文件").text_sm().muted();
        if let Some(info) = app.magnet_info.clone() {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text(&info.name).font_semibold().truncate();
                ui.row().gap(6).children(|ui| {
                    if ui.button("全选").ghost().small().clicked() {
                        app.magnet_selected = info.files.iter().map(|f| f.index).collect();
                    }
                    if ui.button("清空").ghost().small().clicked() {
                        app.magnet_selected.clear();
                    }
                });
            });
            ui.scroll().w_fill().h(300).gap(4).children(|ui| {
                for f in &info.files {
                    let mut chk = app.magnet_selected.contains(&f.index);
                    ui.key(f.index, |ui| {
                        ui.row()
                            .w_fill()
                            .px(8)
                            .py(6)
                            .items_center()
                            .justify_between()
                            .bg(t.muted)
                            .rounded(6)
                            .children(|ui| {
                                if ui.checkbox(&mut chk, &f.path).changed() {
                                    if chk {
                                        app.magnet_selected.insert(f.index);
                                    } else {
                                        app.magnet_selected.remove(&f.index);
                                    }
                                }
                                ui.text(fmt_bytes(f.length)).text_sm().muted().mono();
                            });
                    });
                }
            });
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("magnet_picker_modal");
                }
                if ui
                    .button(format!("开始下载 ({})", app.magnet_selected.len()))
                    .primary()
                    .disabled(app.magnet_selected.is_empty())
                    .clicked()
                {
                    let sel: Vec<i32> = app.magnet_selected.iter().copied().collect();
                    let save_dir = app.default_save_dir();
                    let resolve_id = info.resolve_id.clone();
                    if let (Some(nd), Some(bus)) = (app.normal_dl.clone(), app.bus.clone()) {
                        bus.spawn(move |b| {
                            let res = nd.magnet_submit(&resolve_id, &save_dir, &sel, "");
                            match res {
                                Ok(r) => b.send(AppMsg::MagnetSubmitted(Ok(r.name))),
                                Err(e) => b.send(AppMsg::MagnetSubmitted(Err(e))),
                            }
                        });
                    } else {
                        app.pending_normal_conflict = Some(PendingNormalSubmit {
                            source: resolve_id,
                            save_dir,
                            existing_path: String::new(),
                        });
                    }
                    ui.close_dialog("magnet_picker_modal");
                }
            });
        } else {
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("关闭").outline().clicked() {
                    ui.close_dialog("magnet_picker_modal");
                }
            });
        }
    });
}

fn detect_route(app: &YunxApp) -> InputRoute {
    let raw = app.resolve_input.trim();
    if raw.is_empty() {
        return InputRoute::Empty;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("magnet:?")
        || lower.starts_with("ed2k://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
        || lower.starts_with("thunder://")
        || lower.starts_with("flashget://")
        || lower.starts_with("qqdl://")
        || lower.ends_with(".torrent")
        || lower.ends_with(".metalink")
        || lower.ends_with(".meta4")
    {
        return InputRoute::P2pOrDirect;
    }
    if lower.contains("github.com/") {
        return InputRoute::Github;
    }
    for d in [
        "bilibili.com",
        "b23.tv",
        "douyin.com",
        "xiaohongshu.com",
        "xhslink.com",
        "weibo.com",
        "kuaishou.com",
        "acfun.cn",
        "pixiv.net",
    ] {
        if lower.contains(d) {
            return InputRoute::Video;
        }
    }
    for p in &app.plugins_list {
        if p.enabled && p.matches.iter().any(|m| yunx_pluginsys::glob_match(m, raw)) {
            return InputRoute::Plugin(p.name.clone());
        }
    }
    if yunx_core::share_link::parse_share(raw).is_some() {
        return InputRoute::Share;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        // #5：不匹配任何已知域名的普通 HTTP(S) 链接 → 识别为直链，直接投递普通下载
        return InputRoute::HttpDirect;
    }
    InputRoute::Empty
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #10：同输入两次识别零重算
    #[test]
    fn same_input_reuses_route_cache_without_rebuild() {
        let mut app = YunxApp::base_empty();
        app.resolve_input = "magnet:?xt=urn:btih:abc".into();
        assert_eq!(cached_route(&mut app), InputRoute::P2pOrDirect);
        assert_eq!(app.resolve_route_cache.rebuilds, 1);
        // 同输入第二次：零重算
        assert_eq!(cached_route(&mut app), InputRoute::P2pOrDirect);
        assert_eq!(app.resolve_route_cache.rebuilds, 1, "输入与插件列表未变不应重识别");
    }

    /// #10：输入文本 / 插件列表版本变化后重识别
    #[test]
    fn input_or_plugins_change_triggers_rebuild() {
        let mut app = YunxApp::base_empty();
        app.resolve_input = "https://pan.quark.cn/s/abc".into();
        assert_eq!(cached_route(&mut app), InputRoute::Share);
        // 输入变化 → 重识别
        app.resolve_input = "https://github.com/o/r/releases".into();
        assert_eq!(cached_route(&mut app), InputRoute::Github);
        assert_eq!(app.resolve_route_cache.rebuilds, 2, "输入变化后应重识别");
        // 插件列表版本变化（模拟 PluginsLoaded）→ 重识别
        app.plugins_version += 1;
        assert_eq!(cached_route(&mut app), InputRoute::Github);
        assert_eq!(app.resolve_route_cache.rebuilds, 3, "插件列表版本变化后应重识别");
    }

    #[test]
    fn share_view_cache_reuses_sorts_naturally_and_preserves_orig_index() {
        let mut app = YunxApp::base_empty();
        app.share_files = vec![
            ShareFile { fid: "a".into(), fname: "第10集.mp4".into(), fsize: 100, modify_time: "2025-01-01 00:00:00".into(), ..Default::default() },
            ShareFile { fid: "b".into(), fname: "第2集.mp4".into(), fsize: 500, modify_time: "".into(), ..Default::default() },
            ShareFile { fid: "c".into(), fname: "第9集.mp4".into(), fsize: 300, modify_time: "2026-05-01 12:00:00".into(), ..Default::default() },
            ShareFile { fid: "d".into(), fname: "字幕包".into(), isdir: true, ..Default::default() },
        ];
        // 首次构建：目录置顶，自然序 2→9→10，保留原始下标
        let r1 = take_share_rows(&mut app);
        assert_eq!(app.share_view_cache.rebuilds, 1);
        assert_eq!(
            r1.iter().map(|(_, f, _)| f.fname.as_str()).collect::<Vec<_>>(),
            vec!["字幕包", "第2集.mp4", "第9集.mp4", "第10集.mp4"]
        );
        assert_eq!(r1[1].0, 1);
        return_share_rows(&mut app, r1);

        // 同键复用：零重算
        let r1b = take_share_rows(&mut app);
        assert_eq!(app.share_view_cache.rebuilds, 1);
        return_share_rows(&mut app, r1b);

        // 切到大小降序
        app.share_sort = Some(apply_header_sort_click(app.share_sort, Some(Sort::ascending(COL_SIZE))));
        let r2 = take_share_rows(&mut app);
        assert_eq!(app.share_view_cache.rebuilds, 2);
        assert_eq!(
            r2.iter().map(|(_, f, _)| f.fname.as_str()).collect::<Vec<_>>(),
            vec!["字幕包", "第2集.mp4", "第9集.mp4", "第10集.mp4"]
        );
        return_share_rows(&mut app, r2);

        // 切到修改时间降序：最新在前，空时间沉底
        app.share_sort = Some(apply_header_sort_click(app.share_sort, Some(Sort::ascending(COL_MTIME))));
        let r3 = take_share_rows(&mut app);
        assert_eq!(app.share_view_cache.rebuilds, 3);
        assert_eq!(
            r3.iter().map(|(_, f, _)| f.fname.as_str()).collect::<Vec<_>>(),
            vec!["字幕包", "第9集.mp4", "第10集.mp4", "第2集.mp4"]
        );
        return_share_rows(&mut app, r3);

        // 筛选重建 + 保留原下标
        app.share_filter = "10".into();
        let r4 = take_share_rows(&mut app);
        assert_eq!(app.share_view_cache.rebuilds, 4);
        assert_eq!(r4.len(), 1);
        assert_eq!(r4[0].0, 0);
        return_share_rows(&mut app, r4);
    }
}
