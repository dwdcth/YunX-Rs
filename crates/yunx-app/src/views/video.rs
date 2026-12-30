use cpui::{IconName, Sizing, Style, Ui};

use crate::app::YunxApp;
use crate::bus::ToastKind;
use crate::theme::{
    VIDEO_PLATFORMS, card_style, dialog_header, empty_state, fmt_bytes, page_header,
    platform_display,
};

pub fn render(app: &mut YunxApp, ui: &mut Ui<'_>) {
    page_header(
        ui,
        "视频解析",
        "支持 B站 (?p= 分P)、抖音（系统 Chromium CDP 无头解析）、小红书、微博、快手、AcFun、Pixiv",
        |ui| {
            if ui.button("视频账号").outline().icon(IconName::User).clicked() {
                app.load_video_accounts();
                ui.open_dialog("video_accounts_modal");
            }
        },
    );

    let t = ui.theme();
    let accent = t.accent;
    let success = t.success;

    ui.scroll().w_fill().h_fill().p(24).gap(16).children(|ui| {
        // Input card
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.container(Style::row().w(Sizing::FILL)).children(|ui| {
                    let r = ui
                        .text_input(&mut app.video_input)
                        .placeholder("粘贴视频 / 图文链接（例如 https://www.bilibili.com/video/BV...?p=2）")
                        .clearable()
                        .w_fill().response();
                    if r.focused() {
                        // Esc-隐藏到托盘防误伤：输入框聚焦时上报
                        app.text_editing = true;
                    }
                    if r.submitted() {
                        app.submit_video_parse("");
                    }
                });
                if ui
                    .button("粘贴并解析")
                    .outline()
                    .icon(IconName::Link)
                    .disabled(app.video_busy)
                    .clicked()
                {
                    if let Some(text) = ui.clipboard_text()
                        && !text.trim().is_empty()
                    {
                        app.video_input = text.trim().to_string();
                        app.submit_video_parse("");
                    } else {
                        app.push_toast("剪贴板为空", ToastKind::Warning);
                    }
                }
                if (!app.video_input.is_empty() || app.video_result.is_some())
                    && ui.button("清空").ghost().clicked()
                {
                    app.video_input.clear();
                    app.video_result = None;
                }
                if ui
                    .button(if app.video_busy { "解析中…" } else { "解析" })
                    .primary()
                    .icon(IconName::Search)
                    .disabled(app.video_busy || app.video_input.trim().is_empty())
                    .clicked()
                {
                    app.submit_video_parse("");
                }
            });

            ui.flow().gap(6).children(|ui| {
                for (code, name, needs_login, _) in VIDEO_PLATFORMS {
                    let logged = app.video_accounts.iter().any(|a| a.platform.eq_ignore_ascii_case(code));
                    let dot = if !needs_login || logged {
                        success
                    } else {
                        t.muted_foreground.alpha(0.45)
                    };
                    ui.key(*code, |ui| {
                        ui.container(Style::row().px(10).py(3).gap(6).items_center().bg(t.muted).rounded(999))
                            .children(|ui| {
                                ui.container(Style::row().w(6).h(6).rounded(999).bg(dot))
                                    .children(|_| {});
                                if *needs_login {
                                    if ui.button(*name).ghost().small().clicked() {
                                        app.open_login_modal(code, true, false);
                                        ui.open_dialog("login_modal");
                                    }
                                } else {
                                    ui.text(*name).text_size(12);
                                }
                            });
                    });
                }
            });
        });

        if let Some(res) = app.video_result.clone() {
            // Metadata & action card
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().items_start().justify_between().gap(16).children(|ui| {
                    ui.column().gap(6).w(Sizing::FILL).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.badge(platform_display(&res.platform)).primary();
                            if !res.author.is_empty() {
                                ui.text(format!("@{}", res.author)).text_sm().muted();
                            }
                            if !res.publish_time.is_empty() {
                                ui.text(&res.publish_time).text_sm().muted();
                            }
                        });
                        ui.text(if res.title.is_empty() { "未命名作品" } else { &res.title })
                            .text_size(17)
                            .font_bold();
                        if !res.content.is_empty() {
                            ui.text(&res.content).text_sm().muted();
                        }
                    });
                });

                // Quality & mode toolbar
                ui.row().w_fill().gap(12).items_center().justify_between().children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        if !res.qualities.is_empty() {
                            let opts: Vec<(String, String)> = res
                                .qualities
                                .iter()
                                .map(|q| (q.id.clone(), q.label.clone()))
                                .collect();
                            if app.video_quality.is_empty() {
                                app.video_quality = opts[0].0.clone();
                            }
                            if ui.select(&mut app.video_quality, &opts).changed() {
                                let qid = app.video_quality.clone();
                                app.submit_video_parse(&qid);
                            }
                        }
                        ui.segmented(&mut app.video_mode).small().children(|g| {
                            g.item("merge".to_string(), "音视频合并");
                            g.item("video".to_string(), "仅视频");
                            g.item("audio".to_string(), "仅音频");
                        });
                    });

                    if ui
                        .button("按所选画质下载")
                        .primary()
                        .icon(IconName::Download)
                        .clicked()
                    {
                        app.download_current_video();
                    }
                });
            });

            // Media list
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.text("解析到的媒体流").font_semibold();
                    ui.text(format!("{} 项", res.medias.len())).text_sm().muted();
                });
                if res.medias.is_empty() {
                    empty_state(ui, IconName::Film, "暂无可下载媒体", "请尝试切换画质或登录视频平台账号");
                } else {
                    for (idx, m) in res.medias.iter().enumerate() {
                        let mc = m.clone();
                        let title = res.title.clone();
                        ui.key(idx, |ui| {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(10)
                                .gap(12)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius)
                                .children(|ui| {
                                    ui.row().gap(10).items_center().w(Sizing::FILL).children(|ui| {
                                        ui.icon(if mc.media_type == "image" {
                                            IconName::Eye
                                        } else {
                                            IconName::Film
                                        })
                                        .size(16)
                                        .text_color(accent);
                                        ui.column().gap(2).w(Sizing::FILL).children(|ui| {
                                            ui.text(if mc.label.is_empty() {
                                                &mc.media_type
                                            } else {
                                                &mc.label
                                            })
                                            .font_medium()
                                            .truncate();
                                            ui.text(format!(
                                                "{}{}",
                                                if mc.is_hls { "HLS · " } else { "" },
                                                if mc.size > 0 {
                                                    fmt_bytes(mc.size)
                                                } else {
                                                    "大小未知".to_string()
                                                }
                                            ))
                                            .text_sm()
                                            .muted()
                                            .mono();
                                        });
                                    });
                                    ui.row().gap(6).children(|ui| {
                                        if ui.button("复制链接").ghost().small().clicked() {
                                            ui.copy_text(&mc.url);
                                            app.push_toast("媒体链接已复制", ToastKind::Success);
                                        }
                                        if mc.media_type != "image"
                                            && ui.button("ffplay 预览").outline().small().icon(IconName::Play).clicked()
                                        {
                                            app.preview_video_media(&mc, &title);
                                        }
                                    });
                                });
                        });
                    }
                }
            });
        } else if app.video_busy {
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().py(40).justify_center().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在解析视频信息…").muted();
                });
            });
        } else {
            ui.container(card_style(&t)).children(|ui| {
                empty_state(
                    ui,
                    IconName::Film,
                    "粘贴视频链接开始解析",
                    "B站高清画质建议登录账号；抖音将自动调用系统 Chromium 无头提取",
                );
            });
        }
    });

    // Video accounts modal
    ui.dialog("video_accounts_modal").children(|ui| {
        dialog_header(ui, "视频平台账号", "video_accounts_modal");
        ui.text("支持系统浏览器一键登录 (CDP) 或手动粘贴 Cookie")
            .text_sm()
            .muted();
        ui.scroll().w_fill().max_h(360.0).gap(8).children(|ui| {
            for (code, name, needs_login, hint) in VIDEO_PLATFORMS {
                if !needs_login {
                    continue;
                }
                let acct = app
                    .video_accounts
                    .iter()
                    .find(|a| a.platform.eq_ignore_ascii_case(code))
                    .cloned();
                ui.key(*code, |ui| {
                    ui.row()
                        .w_fill()
                        .p(12)
                        .items_center()
                        .justify_between()
                        .bg(t.muted)
                        .rounded(t.radius)
                        .children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.text(*name).font_semibold();
                                    if let Some(a) = &acct {
                                        ui.badge(if a.nickname.is_empty() { "已登录" } else { &a.nickname })
                                            .success();
                                    } else {
                                        ui.badge("未登录");
                                    }
                                });
                                ui.text(*hint).text_size(11).muted().mono();
                            });
                            if ui
                                .button("登录 / 更新")
                                .primary()
                                .small()
                                .clicked()
                            {
                                ui.close_dialog("video_accounts_modal");
                                app.open_login_modal(code, true, false);
                                ui.open_dialog("login_modal");
                            }
                        });
                });
            }
        });
        ui.row().w_fill().justify_end().gap(8).children(|ui| {
            if ui.button("关闭").outline().clicked() {
                ui.close_dialog("video_accounts_modal");
            }
        });
    });
}
