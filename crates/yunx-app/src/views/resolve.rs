use cpui::{Align, IconName, Sizing, Style, TableColumn, Tone, Ui};
use yunx_core::ShareFile;
use yunx_downloadd::IfExists;

use crate::app::{PendingNormalSubmit, YunxApp};
use crate::bus::{AppMsg, ToastKind};
use crate::theme::{card_style, empty_state, fmt_bytes, fmt_ts, page_header, platform_display};

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputRoute {
    Empty,
    Share,
    Video,
    P2pOrDirect,
    Github,
    Plugin(String),
}

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let busy = app.busy;
    let route = detect_route(app);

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
        // Clipboard banner if a new link was detected
        if let Some(clip_link) = app.clipboard_suggestion.clone() {
            ui.container(
                Style::row()
                    .w_fill()
                    .px(14)
                    .py(10)
                    .gap(10)
                    .items_center()
                    .justify_between()
                    .bg(accent.alpha(0.08))
                    .border(1, accent.alpha(0.28))
                    .rounded(t.radius),
            )
            .children(|ui| {
                ui.row().gap(8).items_center().w(Sizing::FILL).children(|ui| {
                    ui.icon(IconName::Link).size(15).text_color(accent);
                    ui.text("剪贴板检测到链接：").text_sm().font_semibold();
                    ui.text(&clip_link).text_sm().muted().truncate();
                });
                ui.row().gap(6).items_center().children(|ui| {
                    if ui.button("填入并解析").primary().small().clicked() {
                        app.resolve_input = clip_link;
                        app.clipboard_suggestion = None;
                        app.submit_resolve();
                    }
                    if ui.button("忽略").ghost().small().clicked() {
                        app.clipboard_suggestion = None;
                    }
                });
            });
        }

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
                    InputRoute::P2pOrDirect => ("已识别：磁力 / 直链 / FTP / SFTP / 专用链", Tone::Warning),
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

            if ui
                .text_input(&mut app.resolve_input)
                .placeholder("粘贴夸克/UC/百度/139/123/115/光鸭/蓝奏/迅雷分享文本，或 B站/抖音/小红书、magnet:?、ftp://、GitHub 链接…")
                .multiline(3)
                .max_rows(5)
                .w_fill()
                .submitted()
            {
                app.submit_resolve();
            }

            ui.row().w_fill().gap(10).items_center().justify_between().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.container(Style::row().w(160)).children(|ui| {
                        ui.text_input(&mut app.resolve_pwd)
                            .placeholder("提取码（可选）")
                            .clearable()
                            .w_fill();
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
                    if !app.resolve_input.is_empty()
                        && ui.button("清空").ghost().clicked()
                    {
                        app.resolve_input.clear();
                        app.resolve_pwd.clear();
                        app.share_detail = None;
                        app.share_crumbs.clear();
                        app.share_selected.clear();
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
                        if ui.button("全选").ghost().small().clicked() {
                            if app.share_selected.len() == app.share_files.len() {
                                app.share_selected.clear();
                            } else {
                                app.share_selected = (0..app.share_files.len()).collect();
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

                // Breadcrumbs
                let mut jump_to: Option<usize> = None;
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
                if let Some(depth) = jump_to {
                    app.navigate_share_crumb(depth);
                }

                if app.share_files.is_empty() {
                    empty_state(ui, IconName::Folder, "目录为空", "当前分享目录下没有文件");
                } else {
                    let files = app.share_files.clone();
                    let cols = [
                        TableColumn::new("选").w(44),
                        TableColumn::new("文件名").w_fill(),
                        TableColumn::new("大小").w(104).align(Align::End),
                        TableColumn::new("修改时间").w(140),
                        TableColumn::new("操作").w(180).align(Align::End),
                    ];
                    let table_h = ((files.len() as f32) * t.row_height + 40.0).clamp(180.0, 420.0);
                    let mut enter_dir: Option<ShareFile> = None;
                    let mut dl_file: Option<ShareFile> = None;
                    let mut dl_folder: Option<ShareFile> = None;
                    let mut link_file: Option<ShareFile> = None;
                    ui.table(&cols, files.len())
                        .h(table_h)
                        .row_height(t.row_height)
                        .show(|row, i| {
                            let f = &files[i];
                            let mut checked = app.share_selected.contains(&i);
                            row.cell(|ui| {
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked {
                                        app.share_selected.insert(i);
                                    } else {
                                        app.share_selected.remove(&i);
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

    // History modal
    ui.dialog("history_modal")
        .title("解析历史")
        .children(|ui| {
            ui.text("点击可快速填入并重新解析").text_sm().muted();
            ui.column().w(620).gap(10).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text(format!("共 {} 条记录", app.history.len())).text_sm().muted();
                    if !app.history.is_empty()
                        && ui.button("清空历史").danger().small().clicked()
                    {
                        app.clear_history();
                    }
                });
                ui.scroll().w_fill().h(340).gap(6).children(|ui| {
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
            });
        });

    // Direct link modal
    ui.dialog("direct_link_modal")
        .title("直链信息")
        .children(|ui| {
            ui.text("可复制直链地址或使用系统浏览器打开").text_sm().muted();
            ui.column().w(540).gap(10).children(|ui| {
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
                        ui.close_dialog("direct_link_modal");
                    }
                });
            } else {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在获取直链…").muted();
                });
            }
            });
        });

    // Magnet 2-step file picker modal
    if app.show_magnet_modal {
        app.show_magnet_modal = false;
        ui.open_dialog("magnet_picker_modal");
    }
    ui.dialog("magnet_picker_modal")
        .title("磁力文件选择")
        .children(|ui| {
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
    if [
        "pan.quark.cn",
        "drive.uc.cn",
        "pan.baidu.com",
        "yun.139.com",
        "123pan",
        "115.com",
        "guangyapan",
        "ilanzou",
        "lanzou",
        "pan.xunlei.com",
    ]
    .iter()
    .any(|d| lower.contains(d))
    {
        return InputRoute::Share;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return InputRoute::P2pOrDirect;
    }
    InputRoute::Empty
}
