use cpui::{IconName, Sizing, Style, Ui};

use crate::app::{LoginTab, YunxApp};
use crate::theme::{CLOUD_PLATFORMS, VIDEO_PLATFORMS, empty_state};

pub fn render_all(app: &mut YunxApp, ui: &mut Ui<'_>) {
    render_login_modal(app, ui);
    render_legacy_import_modal(app, ui);
    render_bridge_hook_modal(app, ui);
    render_dir_picker_modal(app, ui);
    render_announcements_modal(app, ui);
    render_shutdown_modal(app, ui);
}

fn render_login_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    if app.show_login_modal {
        app.show_login_modal = false;
        ui.open_dialog("login_modal");
    }

    let plat = app.login_platform.clone();
    let is_video = app.login_is_video;
    let (display_name, hint, has_cdp, has_pwd) = if is_video {
        let info = VIDEO_PLATFORMS
            .iter()
            .find(|(c, _, _, _)| c.eq_ignore_ascii_case(&plat))
            .copied();
        match info {
            Some((_, n, _, h)) => (n, h, true, false),
            None => (plat.as_str(), "Cookie", true, false),
        }
    } else if let Some(m) = CLOUD_PLATFORMS.iter().find(|p| p.key == plat) {
        (m.name, m.hint, m.has_cdp, m.has_password)
    } else {
        (plat.as_str(), "Cookie", false, false)
    };

    let t = ui.theme();
    let accent = t.accent;
    let success = t.success;

    ui.dialog("login_modal")
        .title(format!("登录 {display_name}"))
        .children(|ui| {
            ui.text("推荐使用系统浏览器一键登录 (CDP)，自动捕获完整 Cookie（含 HttpOnly）与凭证")
                .text_sm()
                .muted();
            // Login mode tabs
            ui.segmented(&mut app.login_tab).children(|g| {
                if has_cdp {
                    g.item(LoginTab::BrowserCdp, "浏览器一键登录");
                }
                g.item(LoginTab::Cookie, "粘贴凭证");
                if has_pwd {
                    g.item(LoginTab::Password, "密码登录");
                }
            });

            match app.login_tab {
                LoginTab::BrowserCdp => {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .p(16)
                            .gap(12)
                            .bg(t.muted)
                            .rounded(t.radius),
                    )
                    .children(|ui| {
                        ui.row().gap(10).items_center().children(|ui| {
                            ui.container(
                                Style::row()
                                    .w(38)
                                    .h(38)
                                    .items_center()
                                    .justify_center()
                                    .bg(accent.alpha(0.14))
                                    .rounded(10),
                            )
                            .children(|ui| {
                                ui.icon(IconName::Globe).size(20).text_color(accent);
                            });
                            ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                ui.text("系统 Chromium / Chrome / Edge 无依赖授权").font_semibold();
                                ui.text("点击下方按钮后将弹出独立浏览器窗口，完成登录后自动回传凭证并关闭窗口。")
                                    .text_sm()
                                    .muted();
                            });
                        });

                        if app.login_in_progress {
                            ui.row()
                                .w_fill()
                                .p(10)
                                .gap(8)
                                .items_center()
                                .bg(accent.alpha(0.08))
                                .rounded(8)
                                .children(|ui| {
                                    ui.spinner();
                                    ui.text(if app.login_status.is_empty() {
                                        "正在等待浏览器登录完成…"
                                    } else {
                                        &app.login_status
                                    })
                                    .text_sm()
                                    .text_color(accent);
                                });
                        } else if !app.login_status.is_empty() {
                            ui.row()
                                .w_fill()
                                .p(10)
                                .gap(8)
                                .items_center()
                                .bg(success.alpha(0.10))
                                .rounded(8)
                                .children(|ui| {
                                    ui.icon(IconName::Info).size(15).text_color(success);
                                    ui.text(&app.login_status).text_sm();
                                });
                        }

                        ui.row().w_fill().justify_end().gap(8).children(|ui| {
                            if app.login_in_progress {
                                if ui.button("取消等待").danger().clicked() {
                                    app.cancel_browser_login();
                                }
                            } else {
                                if ui.button("取消").outline().clicked() {
                                    ui.close_dialog("login_modal");
                                }
                                if ui
                                    .button("打开系统浏览器登录")
                                    .primary()
                                    .icon(IconName::ExternalLink)
                                    .clicked()
                                {
                                    app.start_browser_login();
                                }
                            }
                        });
                    });
                }

                LoginTab::Cookie => {
                    ui.text(format!("所需凭证格式：{hint}")).text_sm().muted();
                    ui.text_input(&mut app.login_cookie_input)
                        .placeholder("粘贴 Cookie 或凭据内容…")
                        .multiline(4)
                        .max_rows(6)
                        .w_fill();
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button("取消").outline().clicked() {
                            ui.close_dialog("login_modal");
                        }
                        if ui
                            .button("提交凭证")
                            .primary()
                            .disabled(app.login_cookie_input.trim().is_empty())
                            .clicked()
                        {
                            app.submit_cookie_login();
                            ui.close_dialog("login_modal");
                        }
                    });
                }

                LoginTab::Password => {
                    ui.text_input(&mut app.login_account_input)
                        .placeholder("账号 / 手机号 / 邮箱")
                        .w_fill();
                    ui.text_input(&mut app.login_password_input)
                        .placeholder("密码")
                        .password()
                        .w_fill();
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button("取消").outline().clicked() {
                            ui.close_dialog("login_modal");
                        }
                        if ui
                            .button("登录")
                            .primary()
                            .disabled(
                                app.login_account_input.trim().is_empty()
                                    || app.login_password_input.is_empty(),
                            )
                            .clicked()
                        {
                            app.submit_password_login();
                            ui.close_dialog("login_modal");
                        }
                    });
                }
            }
        });
}

fn render_legacy_import_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    if app.show_legacy_modal {
        app.show_legacy_modal = false;
        ui.open_dialog("legacy_import_modal");
    }
    if let Some(st) = app.legacy_status.clone()
        && st.available
    {
        ui.dialog("legacy_import_modal")
            .title("检测到原版 YunX-Desktop 数据")
            .children(|ui| {
                ui.text("是否只读导入原版账号、数据库与设置？原版目录不会被修改或删除。")
                    .text_sm()
                    .muted();
                let t = ui.theme();
                ui.container(Style::column().w_fill().p(12).gap(4).bg(t.muted).rounded(t.radius))
                    .children(|ui| {
                        ui.text(format!("源目录：{}", st.source_dir)).text_sm().mono();
                        ui.text(format!("目标目录：{}", st.target_dir)).text_sm().mono();
                    });
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("暂不导入").outline().clicked() {
                        app.decide_legacy_import(false);
                        ui.close_dialog("legacy_import_modal");
                    }
                    if ui.button("立即导入").primary().clicked() {
                        app.decide_legacy_import(true);
                        ui.close_dialog("legacy_import_modal");
                    }
                });
            });
    }
}

fn render_bridge_hook_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    if app.show_bridge_modal {
        app.show_bridge_modal = false;
        ui.open_dialog("bridge_hook_modal");
    }
    if let Some(req) = app.bridge_hook_queue.first().cloned() {
        ui.dialog("bridge_hook_modal")
            .title("浏览器扩展捕获到下载")
            .children(|ui| {
                ui.text("是否由云析 YunX 接管该下载任务？")
                    .text_sm()
                    .muted();
                ui.text(&req.file_name).font_semibold();
                ui.text(&req.url).text_sm().muted().mono().truncate();
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("交还浏览器").outline().clicked() {
                        app.decide_bridge_hook(&req.id, "return");
                        ui.close_dialog("bridge_hook_modal");
                    }
                    if ui.button("取消下载").ghost().clicked() {
                        app.decide_bridge_hook(&req.id, "cancel");
                        ui.close_dialog("bridge_hook_modal");
                    }
                    if ui.button("接管下载").primary().clicked() {
                        app.decide_bridge_hook(&req.id, "accept");
                        ui.close_dialog("bridge_hook_modal");
                    }
                });
            });
    }
}

fn render_dir_picker_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.dialog("dir_picker_modal")
        .title(if app.dir_picker_for_share {
            "选择转存目标目录"
        } else {
            "选择移动目标目录"
        })
        .children(|ui| {
            let mut jump: Option<usize> = None;
            ui.breadcrumb().children(|b| {
                if b.item("根目录").icon(IconName::Home).clicked() {
                    jump = Some(0);
                }
                for (i, (_, name)) in app.dir_picker_crumbs.iter().enumerate() {
                    if i + 1 == app.dir_picker_crumbs.len() {
                        b.current(name);
                    } else if b.item(name).clicked() {
                        jump = Some(i + 1);
                    }
                }
            });
            if let Some(d) = jump {
                app.navigate_dir_picker(d);
            }

            ui.scroll().w_fill().h(280).gap(4).children(|ui| {
                let dirs: Vec<_> = app
                    .dir_picker_files
                    .iter()
                    .filter(|f| f.isdir)
                    .cloned()
                    .collect();
                if dirs.is_empty() {
                    empty_state(ui, IconName::Folder, "无子文件夹", "可直接保存到当前目录");
                } else {
                    for f in dirs {
                        ui.key(&f.fid, |ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(7)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(6)
                                .children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.icon(IconName::Folder).size(15).text_color(t.accent);
                                        ui.text(&f.fname).text_sm().truncate();
                                    });
                                    if ui.button("进入").ghost().small().clicked() {
                                        let fid = f.fid.clone();
                                        let name = f.fname.clone();
                                        app.load_dir_picker(&fid, Some((fid.clone(), name)));
                                    }
                                });
                        });
                    }
                }
            });

            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("dir_picker_modal");
                }
                if ui.button("确认到此目录").primary().clicked() {
                    app.confirm_dir_picker();
                    ui.close_dialog("dir_picker_modal");
                }
            });
        });
}

fn render_announcements_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.dialog("announcements_modal")
        .title("官方公告")
        .children(|ui| {
            if let Some(detail) = app.announcement_detail.clone() {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text(&detail.title).font_semibold();
                    if ui.button("返回列表").ghost().small().clicked() {
                        app.announcement_detail = None;
                    }
                });
                ui.scroll().w_fill().h(320).p(12).bg(t.muted).rounded(t.radius).children(|ui| {
                    ui.text(&detail.content).text_sm();
                });
            } else {
                ui.scroll().w_fill().h(320).gap(6).children(|ui| {
                    if app.announcements.is_empty() {
                        empty_state(ui, IconName::Bell, "暂无公告", "");
                    } else {
                        for item in app.announcements.clone() {
                            ui.key(&item.id, |ui| {
                                ui.row()
                                    .w_fill()
                                    .p(10)
                                    .items_center()
                                    .justify_between()
                                    .bg(t.muted)
                                    .rounded(t.radius)
                                    .children(|ui| {
                                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                            ui.row().gap(6).items_center().children(|ui| {
                                                if item.is_pinned {
                                                    ui.badge("置顶").primary();
                                                }
                                                if !item.read {
                                                    ui.badge("未读").warning();
                                                }
                                                ui.text(&item.title).font_medium().truncate();
                                            });
                                            ui.text(&item.summary).text_sm().muted().truncate();
                                        });
                                        if ui.button("查看").outline().small().clicked() {
                                            app.open_announcement_detail(&item.id);
                                        }
                                    });
                            });
                        }
                    }
                });
            }
        });
}

fn render_shutdown_modal(app: &mut YunxApp, ui: &mut Ui<'_>) {
    if app.show_shutdown_modal {
        app.show_shutdown_modal = false;
        ui.open_dialog("shutdown_modal");
    }
    if let Some(left) = app.shutdown_countdown {
        ui.dialog("shutdown_modal")
            .title("所有下载已完成")
            .children(|ui| {
                ui.text(format!("系统将在 {left} 秒后自动关机"))
                    .text_sm()
                    .muted();
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消关机").primary().clicked() {
                        app.shutdown_countdown = None;
                        app.settings.shutdown_when_downloads_complete = false;
                        app.update_setting("shutdownWhenDownloadsComplete", "false");
                        ui.close_dialog("shutdown_modal");
                    }
                });
            });
    }
}
