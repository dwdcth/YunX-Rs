use cpui::{Align, Color, IconName, Sort, SortDirection, Style, TableColumn, Ui};
use yunx_core::ShareFile;
use yunx_core::cloud::{FileSortDir, FileSortField, compare_file_entry, normalize_modify_time};

use crate::app::YunxApp;
use crate::bus::ToastKind;
use crate::theme::{
    CLOUD_PLATFORMS, card_style, dialog_header, empty_state, fmt_bytes, page_header,
};

pub(crate) const COL_NAME: usize = 1;
pub(crate) const COL_SIZE: usize = 2;
pub(crate) const COL_MTIME: usize = 3;

fn sort_spec(sort: Option<Sort>) -> (FileSortField, FileSortDir) {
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

/// 将 CPUI 表头点击后的三态切换（Asc → Desc → None）收敛为清晰的二态切换：
/// - 切换到不同列：文件名默认升序（1→9→10），大小/修改时间默认降序（最大/最新在前）；
/// - 重复点击当前列：直接翻转 Asc ⇄ Desc。
pub(crate) fn apply_header_sort_click(prev: Option<Sort>, toggled: Option<Sort>) -> Sort {
    match (prev, toggled) {
        (Some(p), Some(n)) if p.column != n.column => {
            if n.column == COL_NAME {
                Sort::ascending(n.column)
            } else {
                Sort::descending(n.column)
            }
        }
        (None, Some(n)) => {
            if n.column == COL_NAME {
                Sort::ascending(n.column)
            } else {
                Sort::descending(n.column)
            }
        }
        (Some(p), None) => Sort::ascending(p.column),
        (_, Some(n)) => n,
        (None, None) => Sort::ascending(COL_NAME),
    }
}

/// #10：网盘目录过滤与排序缓存——键=(目录数据版本, 筛选词, 排序状态)，未变则整帧复用上次结果
/// （免每帧对全目录 to_ascii_lowercase + 自然排序 + 克隆）。行 Vec 采用
/// 「本帧借出、帧末归还」模式，渲染闭包内可自由 `&mut app`。
#[derive(Default)]
pub(crate) struct DriveViewCache {
    built: bool,
    /// 行已借出未归还（异常路径漏还时下帧自动重建，自愈）
    leased: bool,
    key: (u64, String, Option<Sort>),
    pub(crate) rows: Vec<(usize, ShareFile)>,
    /// 测试观测：缓存重建次数
    pub(crate) rebuilds: u32,
}

impl DriveViewCache {
    pub(crate) fn clear(&mut self) {
        self.built = false;
        self.leased = false;
        self.key.1.clear();
        self.rows.clear();
        self.rows.shrink_to_fit();
    }
}

/// #10：取本帧目录渲染行。键命中则零重建直接复用；帧末须 [`return_rows`] 归还。
pub(crate) fn take_rows(app: &mut YunxApp) -> Vec<(usize, ShareFile)> {
    let filter = app.drive_filter.trim().to_ascii_lowercase();
    let sort = app.drive_sort;
    let key = (app.drive_files_version, filter.clone(), sort);
    let cache = &app.drive_view_cache;
    if !cache.built || cache.leased || cache.key != key {
        let (field, dir) = sort_spec(sort);
        let filtered: Vec<(usize, ShareFile)> = if field == FileSortField::ModifyTime {
            // 修改时间排序时预归一一次，避免排序比较器重复解析时间戳
            let mut keyed: Vec<(usize, ShareFile, String)> = app
                .drive_files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    filter.is_empty() || f.fname.to_ascii_lowercase().contains(&filter)
                })
                .map(|(i, f)| (i, f.clone(), normalize_modify_time(&f.modify_time)))
                .collect();
            keyed.sort_by(|a, b| {
                compare_file_entry(
                    a.1.isdir, &a.1.fname, a.1.fsize, &a.2,
                    b.1.isdir, &b.1.fname, b.1.fsize, &b.2,
                    field, dir,
                )
            });
            keyed.into_iter().map(|(i, f, _)| (i, f)).collect()
        } else {
            let mut rows: Vec<(usize, ShareFile)> = app
                .drive_files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    filter.is_empty() || f.fname.to_ascii_lowercase().contains(&filter)
                })
                .map(|(i, f)| (i, f.clone()))
                .collect();
            rows.sort_by(|a, b| {
                compare_file_entry(
                    a.1.isdir, &a.1.fname, a.1.fsize, "",
                    b.1.isdir, &b.1.fname, b.1.fsize, "",
                    field, dir,
                )
            });
            rows
        };
        let c = &mut app.drive_view_cache;
        c.rows = filtered;
        c.built = true;
        c.rebuilds += 1;
        app.drive_view_cache.key = key;
    }
    app.drive_view_cache.leased = true;
    std::mem::take(&mut app.drive_view_cache.rows)
}

/// #10：归还本帧借出的目录渲染行（O(1) 指针交接，无克隆）
pub(crate) fn return_rows(app: &mut YunxApp, rows: Vec<(usize, ShareFile)>) {
    app.drive_view_cache.rows = rows;
    app.drive_view_cache.leased = false;
}

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let cur_plat = app.drive_platform.clone();
    let plat_meta = CLOUD_PLATFORMS
        .iter()
        .find(|p| p.key == cur_plat)
        .copied()
        .unwrap_or(CLOUD_PLATFORMS[0]);

    page_header(
        ui,
        "我的网盘",
        "多网盘统一浏览、管理、转存、分享与流媒体预览",
        |ui| {
            if ui.button("刷新").outline().icon(IconName::Refresh).clicked() {
                app.load_cloud_list(&cur_plat, &app.drive_dir_fid.clone(), None);
                app.load_quotas();
            }
            if ui
                .button(if app.has_account(&cur_plat) {
                    "账号与登录"
                } else {
                    "登录网盘"
                })
                .primary()
                .icon(IconName::LogIn)
                .clicked()
            {
                app.open_login_modal(&cur_plat, false, false);
                ui.open_dialog("login_modal");
            }
        },
    );

    let t = ui.theme();
    let accent = t.accent;
    let success = t.success;
    let muted_fg = t.muted_foreground;

    ui.scroll().w_fill().h_fill().p(24).gap(14).children(|ui| {
        // Platform pill strip with login status dots
        ui.flow().gap(6).children(|ui| {
            for p in CLOUD_PLATFORMS {
                let selected = p.key == cur_plat;
                let logged = app.has_account(p.key);
                let dot = if logged { success } else { muted_fg.alpha(0.45) };
                ui.key(p.key, |ui| {
                    let resp = ui
                        .container(
                            Style::row()
                                .px(12)
                                .py(7)
                                .gap(6)
                                .items_center()
                                .bg(if selected {
                                    accent.alpha(0.14)
                                } else {
                                    t.surface
                                })
                                .border(
                                    1,
                                    if selected { accent } else { t.border },
                                )
                                .rounded(999),
                        )
                        .children(|ui| {
                            ui.container(Style::row().w(7).h(7).rounded(999).bg(dot))
                                .children(|_| {});
                            let btn = ui.button(p.short).ghost().small();
                            btn.clicked()
                        });
                    if resp {
                        app.drive_platform = p.key.to_string();
                        app.drive_crumbs.clear();
                        app.drive_dir_fid = "0".to_string();
                        app.drive_selected.clear();
                        app.drive_filter.clear();
                        app.drive_table_selected = None;
                        app.load_cloud_list(p.key, "0", None);
                    }
                });
            }
        });

        // Account & quota card
        let accounts = app.accounts_for(&cur_plat);
        let quota = app.quotas.get(&cur_plat).and_then(|q| q.clone());
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().gap(16).children(|ui| {
                ui.row().gap(12).items_center().children(|ui| {
                    ui.container(
                        Style::row()
                            .w(40)
                            .h(40)
                            .items_center()
                            .justify_center()
                            .bg(Color::hex(plat_meta.color).alpha(0.14))
                            .rounded(10),
                    )
                    .children(|ui| {
                        ui.icon(IconName::Cloud)
                            .size(20)
                            .text_color(Color::hex(plat_meta.color));
                    });
                    ui.column().gap(2).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text(plat_meta.name).font_semibold();
                            if let Some(primary) = accounts.iter().find(|a| a.is_primary).or_else(|| accounts.first()) {
                                ui.badge(if primary.nickname.is_empty() {
                                    &primary.id
                                } else {
                                    &primary.nickname
                                })
                                .success();
                            } else {
                                ui.badge("未登录");
                            }
                        });
                        if let Some(q) = &quota {
                            let pct = if q.total > 0 {
                                ((q.used as f64 / q.total as f64) * 100.0).clamp(0.0, 100.0)
                            } else {
                                0.0
                            };
                            ui.text(format!(
                                "已用 {} / {}（{pct:.1}%）",
                                fmt_bytes(q.used),
                                fmt_bytes(q.total)
                            ))
                            .text_sm()
                            .muted()
                            .mono();
                        } else {
                            ui.text(if accounts.is_empty() {
                                "点击右侧「登录网盘」通过系统浏览器一键授权"
                            } else {
                                "暂未获取到容量信息"
                            })
                            .text_sm()
                            .muted();
                        }
                    });
                });

                ui.row().gap(8).items_center().children(|ui| {
                    if accounts.len() > 1 {
                        let mut cur_id = accounts
                            .iter()
                            .find(|a| a.is_primary)
                            .map(|a| a.id.clone())
                            .unwrap_or_default();
                        let opts: Vec<(String, String)> = accounts
                            .iter()
                            .map(|a| {
                                let label = if !a.remark.is_empty() {
                                    a.remark.clone()
                                } else if !a.nickname.is_empty() {
                                    a.nickname.clone()
                                } else {
                                    a.id.clone()
                                };
                                (a.id.clone(), label)
                            })
                            .collect();
                        if ui.select(&mut cur_id, &opts).changed() {
                            app.set_primary_account(&cur_plat, &cur_id);
                        }
                    }
                    if ui.button("新增账号").outline().small().icon(IconName::Plus).clicked() {
                        app.open_login_modal(&cur_plat, false, true);
                        ui.open_dialog("login_modal");
                    }
                });
            });
            if let Some(q) = &quota
                && q.total > 0
            {
                let frac = (q.used as f64 / q.total as f64).clamp(0.0, 1.0);
                ui.progress(frac);
            }
        });

        // Main file browser card
        ui.container(card_style(&t)).children(|ui| {
            // #10：提前取出本帧缓存行，供工具栏「全选 / 取消全选」与计数摘要使用；
            // 行 Vec 本帧借出（闭包内可自由 &mut app），卡片末尾统一归还
            let filtered = take_rows(app);
            let total_count = app.drive_files.len();
            let shown_count = filtered.len();
            let has_filter = !app.drive_filter.trim().is_empty();
            let all_visible_selected = shown_count > 0
                && filtered
                    .iter()
                    .all(|(orig_i, _)| app.drive_selected.contains(orig_i));

            // Toolbar
            ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                let mut jump_to: Option<usize> = None;
                ui.row().gap(6).items_center().children(|ui| {
                    if !app.drive_crumbs.is_empty()
                        && ui
                            .button("上级")
                            .outline()
                            .small()
                            .icon(IconName::ArrowUp)
                            .clicked()
                    {
                        jump_to = Some(app.drive_crumbs.len() - 1);
                    }
                    ui.breadcrumb().children(|b| {
                        if b.item("根目录").icon(IconName::Home).clicked() {
                            jump_to = Some(0);
                        }
                        for (idx, (_, name)) in app.drive_crumbs.iter().enumerate() {
                            if idx + 1 == app.drive_crumbs.len() {
                                b.current(name);
                            } else if b.item(name).clicked() {
                                jump_to = Some(idx + 1);
                            }
                        }
                    });
                });
                if let Some(d) = jump_to {
                    app.navigate_drive_crumb(d);
                }

                ui.row().gap(6).items_center().children(|ui| {
                    ui.container(Style::row().w(180)).children(|ui| {
                        let r = ui.text_input(&mut app.drive_filter)
                            .placeholder("筛选当前目录…")
                            .clearable()
                            .w_fill().response();
                        if r.focused() {
                            // Esc-隐藏到托盘防误伤：输入框聚焦时上报
                            app.text_editing = true;
                        }
                    });
                    if ui.button("新建文件夹").outline().small().icon(IconName::FolderPlus).clicked() {
                        app.mkdir_name.clear();
                        ui.open_dialog("drive_mkdir_modal");
                    }
                });
            });

            // Selection / summary bar
            if !app.drive_loading && total_count > 0 {
                let sel_count = app.drive_selected.len();
                let mut summary = if has_filter {
                    format!("命中 {shown_count} / {total_count} 项")
                } else {
                    format!("共 {total_count} 项")
                };
                if sel_count > 0 {
                    summary.push_str(&format!(" · 已选 {sel_count} 项"));
                }
                ui.row().w_fill().items_center().justify_between().gap(8).children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text(summary).text_size(12).muted();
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
                                for (orig_i, _) in &filtered {
                                    app.drive_selected.remove(orig_i);
                                }
                            } else {
                                for (orig_i, _) in &filtered {
                                    app.drive_selected.insert(*orig_i);
                                }
                            }
                        }
                    });
                    if sel_count > 0 {
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui
                                .button(format!("下载选中 ({sel_count})"))
                                .primary()
                                .small()
                                .icon(IconName::Download)
                                .clicked()
                            {
                                app.cloud_download_selected(&cur_plat);
                            }
                            if ui.button("移动").outline().small().icon(IconName::Move).clicked() {
                                app.open_dir_picker_for_move(&cur_plat);
                                ui.open_dialog("dir_picker_modal");
                            }
                            if ui.button("分享").outline().small().icon(IconName::Share).clicked() {
                                app.share_create_title.clear();
                                app.share_create_pass.clear();
                                ui.open_dialog("drive_share_modal");
                            }
                            if ui.button("删除").danger().small().icon(IconName::Trash).clicked() {
                                ui.open_dialog("drive_delete_confirm");
                            }
                        });
                    }
                });
            }

            if app.drive_loading {
                ui.row().w_fill().py(40).justify_center().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在加载目录…").muted();
                });
            } else if filtered.is_empty() && !app.drive_files.is_empty() {
                ui.column().w_fill().gap(10).items_center().children(|ui| {
                    empty_state(
                        ui,
                        IconName::Search,
                        "没有匹配筛选的文件",
                        "尝试更换关键词，或点击下方按钮清空筛选",
                    );
                    if ui.button("清空筛选").outline().small().clicked() {
                        app.drive_filter.clear();
                        app.drive_table_selected = None;
                    }
                });
            } else if filtered.is_empty() {
                empty_state(
                    ui,
                    IconName::Folder,
                    if accounts.is_empty() {
                        "尚未登录该网盘"
                    } else {
                        "当前目录为空"
                    },
                    if accounts.is_empty() {
                        "请先登录账号后再浏览云盘文件"
                    } else {
                        "可点击右上角新建文件夹或刷新目录"
                    },
                );
            } else {
                let cols = [
                    TableColumn::new("选").w(44),
                    TableColumn::new("文件名").w_fill().sortable(),
                    TableColumn::new("大小").w(104).align(Align::End).sortable(),
                    TableColumn::new("修改时间").w(160).sortable(),
                    TableColumn::new("操作").w(220).align(Align::End),
                ];
                let table_h = ((filtered.len() as f32) * t.row_height + 40.0).clamp(220.0, 480.0);
                let mut enter_dir: Option<ShareFile> = None;
                let mut dl_file: Option<ShareFile> = None;
                let mut preview_file: Option<ShareFile> = None;
                let mut rename_file: Option<ShareFile> = None;
                let prev_sort = app.drive_sort;
                app.drive_table_selected = app
                    .drive_table_selected
                    .filter(|&i| i < filtered.len());
                let table_resp = ui
                    .table(&cols, filtered.len())
                    .h(table_h)
                    .row_height(t.row_height)
                    .selected(&mut app.drive_table_selected)
                    .sort(&mut app.drive_sort)
                    .show(|row, idx| {
                        let (orig_i, f) = &filtered[idx];
                        let mut chk = app.drive_selected.contains(orig_i);
                        row.cell(|ui| {
                            if ui.checkbox(&mut chk, "").changed() {
                                if chk {
                                    app.drive_selected.insert(*orig_i);
                                } else {
                                    app.drive_selected.remove(orig_i);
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
                            ui.text(if f.modify_time.is_empty() {
                                "—".to_string()
                            } else {
                                f.modify_time.clone()
                            })
                            .text_sm()
                            .muted()
                            .truncate();
                        });
                        row.cell(|ui| {
                            ui.row().gap(4).items_center().children(|ui| {
                                if !f.isdir {
                                    if ui.button("下载").primary().small().clicked() {
                                        dl_file = Some(f.clone());
                                    }
                                    if is_media_name(&f.fname)
                                        && ui.button("预览").outline().small().clicked()
                                    {
                                        preview_file = Some(f.clone());
                                    }
                                }
                                if ui.button("重命名").ghost().small().clicked() {
                                    rename_file = Some(f.clone());
                                }
                            });
                        });
                    });

                if table_resp.sort_changed() {
                    app.drive_sort = Some(apply_header_sort_click(prev_sort, app.drive_sort));
                    app.drive_table_selected = None;
                }
                if enter_dir.is_none()
                    && dl_file.is_none()
                    && preview_file.is_none()
                    && rename_file.is_none()
                    && let Some(display_idx) = table_resp.activated()
                    && let Some((orig_i, f)) = filtered.get(display_idx)
                {
                    if f.isdir {
                        enter_dir = Some(f.clone());
                    } else if !app.drive_selected.insert(*orig_i) {
                        app.drive_selected.remove(orig_i);
                    }
                }

                if let Some(dir) = enter_dir {
                    let fid = dir.fid.clone();
                    let name = dir.fname.clone();
                    app.drive_selected.clear();
                    app.drive_filter.clear();
                    app.drive_table_selected = None;
                    app.load_cloud_list(&cur_plat, &fid, Some((fid.clone(), name)));
                }
                if let Some(f) = dl_file {
                    app.cloud_download_file(&cur_plat, f);
                }
                if let Some(f) = preview_file {
                    app.cloud_preview_file(&cur_plat, f);
                }
                if let Some(f) = rename_file {
                    app.rename_new_name = f.fname.clone();
                    app.rename_target = Some(f);
                    ui.open_dialog("drive_rename_modal");
                }
            }

            // #10：归还本帧借出的目录渲染行（后续弹窗渲染可正常 &mut app）
            return_rows(app, filtered);
        });
    });

    // Mkdir dialog
    ui.dialog("drive_mkdir_modal").children(|ui| {
        dialog_header(ui, "新建文件夹", "drive_mkdir_modal");
        let r = ui.text_input(&mut app.mkdir_name)
            .placeholder("请输入文件夹名称")
            .autofocus()
            .w_fill().response();
        if r.focused() {
            app.text_editing = true;
        }
        let mut submit_mkdir = r.submitted() && !app.mkdir_name.trim().is_empty();
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("取消").outline().clicked() {
                ui.close_dialog("drive_mkdir_modal");
            }
            if ui
                .button("创建")
                .primary()
                .disabled(app.mkdir_name.trim().is_empty())
                .clicked()
            {
                submit_mkdir = true;
            }
        });
        if submit_mkdir {
            let name = app.mkdir_name.trim().to_string();
            app.cloud_mkdir(&cur_plat, &name);
            ui.close_dialog("drive_mkdir_modal");
        }
    });

    // Rename dialog
    ui.dialog("drive_rename_modal").children(|ui| {
        if dialog_header(ui, "重命名", "drive_rename_modal") {
            app.rename_target = None;
        }
        let r = ui.text_input(&mut app.rename_new_name)
            .placeholder("新名称")
            .autofocus()
            .w_fill().response();
        if r.focused() {
            app.text_editing = true;
        }
        let mut submit_rename = r.submitted() && !app.rename_new_name.trim().is_empty();
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("取消").outline().clicked() {
                app.rename_target = None;
                ui.close_dialog("drive_rename_modal");
            }
            if ui
                .button("确认")
                .primary()
                .disabled(app.rename_new_name.trim().is_empty())
                .clicked()
            {
                submit_rename = true;
            }
        });
        if submit_rename {
            if let Some(target) = app.rename_target.take() {
                let nn = app.rename_new_name.trim().to_string();
                app.cloud_rename(&cur_plat, target, &nn);
            }
            ui.close_dialog("drive_rename_modal");
        }
    });
    if ui.dialog_dismissed("drive_rename_modal") {
        app.rename_target = None;
    }

    // Share create dialog
    ui.dialog("drive_share_modal").children(|ui| {
        dialog_header(ui, "创建分享链接", "drive_share_modal");
        ui.text(format!("已选 {} 个项目", app.drive_selected.len())).text_sm().muted();
        let r1 = ui.text_input(&mut app.share_create_title)
            .placeholder("分享标题（可选）")
            .w_fill().response();
        if r1.focused() {
            app.text_editing = true;
        }
        let r2 = ui.text_input(&mut app.share_create_pass)
            .placeholder("提取码（可选）")
            .w_fill().response();
        if r2.focused() {
            app.text_editing = true;
        }
        let mut submit_share = r1.submitted() || r2.submitted();
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("取消").outline().clicked() {
                ui.close_dialog("drive_share_modal");
            }
            if ui.button("生成链接").primary().clicked() {
                submit_share = true;
            }
        });
        if submit_share {
            app.cloud_create_share(&cur_plat);
            ui.close_dialog("drive_share_modal");
        }
    });

    // Delete confirm alert
    let count = app.drive_selected.len();
    if ui
        .alert_dialog("drive_delete_confirm", "确认删除网盘文件？")
        .description(format!("将删除选中的 {count} 个项目，操作可能无法撤销。"))
        .cancel("取消")
        .confirm("删除")
        .danger()
        .confirmed()
    {
        app.cloud_delete_selected(&cur_plat);
    }

    if app.show_created_share_modal {
        app.show_created_share_modal = false;
        ui.open_dialog("created_share_modal");
    }
    if let Some(ref link) = app.created_share_url.clone() {
        ui.dialog("created_share_modal").children(|ui| {
            if dialog_header(ui, "分享已创建", "created_share_modal") {
                app.created_share_url = None;
            }
            let mut val = link.clone();
            ui.text_input(&mut val).read_only().multiline(2).w_fill();
            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("复制").primary().clicked() {
                    ui.copy_text(link);
                    app.push_toast("分享链接已复制", ToastKind::Success);
                }
                if ui.button("关闭").outline().clicked() {
                    app.created_share_url = None;
                    ui.close_dialog("created_share_modal");
                }
            });
        });
    }
    if ui.dialog_dismissed("created_share_modal") {
        app.created_share_url = None;
    }
}

fn is_media_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    [".mp4", ".mkv", ".mov", ".webm", ".flv", ".mp3", ".flac", ".m4a", ".wav"]
        .iter()
        .any(|ext| l.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_app_with_files() -> YunxApp {
        let mut app = YunxApp::base_empty();
        app.drive_files = vec![
            ShareFile { fid: "1".into(), fname: "Movie.4K.mkv".into(), fsize: 100, ..Default::default() },
            ShareFile { fid: "2".into(), fname: "文档.docx".into(), fsize: 1, ..Default::default() },
        ];
        app
    }

    /// #10：同键两次构建零重算
    #[test]
    fn same_key_reuses_cache_without_rebuild() {
        let mut app = demo_app_with_files();
        let rows = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 1);
        assert_eq!(rows.len(), 2);
        return_rows(&mut app, rows);

        let rows2 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 1, "键未变化不应重建");
        assert_eq!(rows2.len(), 2);
        return_rows(&mut app, rows2);
    }

    /// #10：目录数据版本 / 筛选词变化后重建
    #[test]
    fn version_or_filter_change_triggers_rebuild() {
        let mut app = demo_app_with_files();
        let rows = take_rows(&mut app);
        return_rows(&mut app, rows);
        // 数据版本变化（模拟 CloudListLoaded 替换目录）
        app.drive_files_version += 1;
        let rows2 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 2, "数据版本变化后应重建");
        return_rows(&mut app, rows2);
        // 筛选词变化：大小写不敏感子串过滤
        app.drive_filter = "movie".into();
        let rows3 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 3, "筛选词变化后应重建");
        assert_eq!(rows3.len(), 1, "过滤应只命中 Movie.4K.mkv");
        assert_eq!(rows3[0].1.fname, "Movie.4K.mkv");
        return_rows(&mut app, rows3);
    }

    #[test]
    fn sort_change_rebuilds_cache_and_uses_natural_order_and_preserves_orig_index() {
        let mut app = YunxApp::base_empty();
        app.drive_files = vec![
            ShareFile { fid: "a".into(), fname: "第10集.mp4".into(), fsize: 100, modify_time: "2025-01-01 00:00:00".into(), ..Default::default() },
            ShareFile { fid: "b".into(), fname: "第2集.mp4".into(), fsize: 500, modify_time: "".into(), ..Default::default() },
            ShareFile { fid: "c".into(), fname: "第9集.mp4".into(), fsize: 300, modify_time: "2026-05-01 12:00:00".into(), ..Default::default() },
            ShareFile { fid: "d".into(), fname: "合集".into(), isdir: true, ..Default::default() },
        ];
        // 默认按文件名升序：目录置顶，10 排在 9 后面，orig_i 保留原下标供复选框使用
        let r1 = take_rows(&mut app);
        assert_eq!(r1.iter().map(|(_, f)| f.fname.as_str()).collect::<Vec<_>>(), vec!["合集", "第2集.mp4", "第9集.mp4", "第10集.mp4"]);
        assert_eq!(r1[1].0, 1);
        return_rows(&mut app, r1);

        // 切到大小降序
        app.drive_sort = Some(apply_header_sort_click(app.drive_sort, Some(Sort::ascending(COL_SIZE))));
        assert_eq!(app.drive_sort, Some(Sort::descending(COL_SIZE)));
        let r2 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 2);
        assert_eq!(r2.iter().map(|(_, f)| f.fname.as_str()).collect::<Vec<_>>(), vec!["合集", "第2集.mp4", "第9集.mp4", "第10集.mp4"]);
        return_rows(&mut app, r2);

        // 再点大小列：从 Desc 切到 Asc（跳过 None）
        app.drive_sort = Some(apply_header_sort_click(app.drive_sort, None));
        assert_eq!(app.drive_sort, Some(Sort::ascending(COL_SIZE)));
        let r3 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 3);
        assert_eq!(r3.iter().map(|(_, f)| f.fname.as_str()).collect::<Vec<_>>(), vec!["合集", "第10集.mp4", "第9集.mp4", "第2集.mp4"]);
        return_rows(&mut app, r3);

        // 切到修改时间降序：最新在前，空时间沉底
        app.drive_sort = Some(apply_header_sort_click(app.drive_sort, Some(Sort::ascending(COL_MTIME))));
        assert_eq!(app.drive_sort, Some(Sort::descending(COL_MTIME)));
        let r4 = take_rows(&mut app);
        assert_eq!(app.drive_view_cache.rebuilds, 4);
        assert_eq!(r4.iter().map(|(_, f)| f.fname.as_str()).collect::<Vec<_>>(), vec!["合集", "第9集.mp4", "第10集.mp4", "第2集.mp4"]);
        return_rows(&mut app, r4);
    }
}
